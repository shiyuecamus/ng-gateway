//! Exact data-set member to complete point-state projection for one RCB.
//! Field updates are transient until a verified GI and host receipt establish Current.

use crate::{
    association::error,
    config::{config_error, Limits},
    handle::{MmsCatalog, ReportEngineering},
    mapping::{self, MemberType},
};
use chrono::{DateTime, Utc};
use ng_gateway_sdk::sample::time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus};
use ng_gateway_sdk::{
    error::DriverResult,
    ingress::{IngressGeneration, PointPatch, SourceTimeUpdate, SourceTimestamp},
    sample::{PointSample, SourceQuality},
    value::NGValue,
};
use ng_proto_iec61850::mms::{
    data::AccessResult,
    report::{
        self,
        order::{Decision, Disposition},
    },
};
use std::{mem::size_of, sync::Arc};

#[derive(Clone, Copy)]
enum FieldKind {
    Value,
    Quality,
    Time,
}

struct FieldTarget {
    point_slot: usize,
    kind: FieldKind,
    path: Vec<usize>,
}

struct PointTarget {
    point_index: usize,
    quality_required: bool,
    time_required: bool,
}

pub(crate) struct ReportProjection {
    member_shapes: Vec<MemberType>,
    by_member: Vec<Vec<FieldTarget>>,
    points: Vec<PointTarget>,
}

#[derive(Default)]
struct StagedPoint {
    value: Option<NGValue>,
    quality: Option<SourceQuality>,
    time: Option<SourceTimestamp>,
    protocol_time: Option<DateTime<Utc>>,
    received_time: Option<DateTime<Utc>>,
}

pub(crate) struct StagedFields {
    points: Vec<StagedPoint>,
    touched: Vec<usize>,
    descriptor_bytes: usize,
    retained_bytes: usize,
    max_bytes: usize,
}

impl StagedFields {
    pub(crate) fn new(count: usize, max_bytes: usize) -> DriverResult<Self> {
        let mut points = Vec::new();
        points
            .try_reserve_exact(count)
            .map_err(|cause| error(format!("GI point staging allocation failed: {cause}")))?;
        points.resize_with(count, StagedPoint::default);
        let mut touched = Vec::new();
        touched
            .try_reserve_exact(count)
            .map_err(|cause| error(format!("report touched-point allocation failed: {cause}")))?;
        let descriptor_bytes = points
            .capacity()
            .checked_mul(size_of::<StagedPoint>())
            .and_then(|bytes| {
                bytes.checked_add(touched.capacity().checked_mul(size_of::<usize>())?)
            })
            .ok_or_else(|| error("report point staging byte charge overflow"))?;
        if descriptor_bytes > max_bytes {
            return Err(error("report point staging descriptors exceed byte quota"));
        }
        Ok(Self {
            points,
            touched,
            descriptor_bytes,
            retained_bytes: descriptor_bytes,
            max_bytes,
        })
    }

    fn replace_charge(&mut self, old: usize, new: usize) -> DriverResult<()> {
        let total = self
            .retained_bytes
            .checked_sub(old)
            .and_then(|bytes| bytes.checked_add(new))
            .ok_or_else(|| error("GI point staging byte charge overflow"))?;
        if total > self.max_bytes {
            return Err(error("GI point staging byte quota exceeded"));
        }
        self.retained_bytes = total;
        Ok(())
    }
}

fn value_bytes(value: &NGValue) -> usize {
    match value {
        NGValue::String(value) => value.len(),
        NGValue::Binary(value) => value.len(),
        _ => 0,
    }
}

fn quality_bytes(value: &SourceQuality) -> usize {
    value
        .raw
        .as_ref()
        .map_or(0, |raw| raw.protocol.len().saturating_add(raw.bytes.len()))
}

fn time_bytes(value: &SourceTimestamp) -> usize {
    value
        .quality
        .as_ref()
        .and_then(|quality| quality.raw.as_ref())
        .map_or(0, |raw| raw.protocol.len().saturating_add(raw.bytes.len()))
}

impl ReportProjection {
    pub(crate) fn compile(
        member_shapes: Vec<MemberType>,
        engineering: &ReportEngineering,
        catalog: &MmsCatalog,
        charged: &mut usize,
        limits: &Limits,
    ) -> DriverResult<Self> {
        let mut by_member = Vec::new();
        by_member
            .try_reserve_exact(member_shapes.len())
            .map_err(|cause| {
                config_error(format!("report projection allocation failed: {cause}"))
            })?;
        by_member.resize_with(member_shapes.len(), Vec::new);
        let mut points = Vec::new();
        points
            .try_reserve_exact(engineering.points.len())
            .map_err(|cause| {
                config_error(format!(
                    "report point projection allocation failed: {cause}"
                ))
            })?;
        let mut bytes = by_member
            .capacity()
            .checked_mul(size_of::<Vec<FieldTarget>>())
            .and_then(|value| {
                value.checked_add(points.capacity().checked_mul(size_of::<PointTarget>())?)
            })
            .ok_or_else(|| config_error("report projection byte charge overflow"))?;
        for (point_slot, binding) in engineering.points.iter().enumerate() {
            points.push(PointTarget {
                point_index: binding.point_index,
                quality_required: binding.quality.is_some(),
                time_required: binding.time.is_some(),
            });
            for (field, kind) in [
                (Some(&binding.value), FieldKind::Value),
                (binding.quality.as_ref(), FieldKind::Quality),
                (binding.time.as_ref(), FieldKind::Time),
            ] {
                let Some(field) = field else { continue };
                let shape = member_shapes.get(field.member_index).ok_or_else(|| {
                    config_error("report projection member index exceeds verified shape count")
                })?;
                let (path, _) = shape
                    .shape()?
                    .path(
                        field
                            .path
                            .iter()
                            .map(ng_proto_iec61850::mms::model::Step::from),
                    )
                    .map_err(|cause| config_error(cause.to_string()))?;
                let target = FieldTarget {
                    point_slot,
                    kind,
                    path,
                };
                bytes = bytes
                    .checked_add(
                        target
                            .path
                            .capacity()
                            .checked_mul(size_of::<usize>())
                            .ok_or_else(|| {
                                config_error("report projection byte charge overflow")
                            })?,
                    )
                    .ok_or_else(|| config_error("report projection byte charge overflow"))?;
                by_member
                    .get_mut(field.member_index)
                    .ok_or_else(|| config_error("report projection member bucket is absent"))?
                    .push(target);
            }
        }
        for targets in &by_member {
            bytes = bytes
                .checked_add(
                    targets
                        .capacity()
                        .checked_mul(size_of::<FieldTarget>())
                        .ok_or_else(|| config_error("report projection byte charge overflow"))?,
                )
                .ok_or_else(|| config_error("report projection byte charge overflow"))?;
        }
        *charged = charged
            .checked_add(bytes)
            .filter(|total| *total <= limits.max_schema_bytes)
            .ok_or_else(|| config_error("report projection exceeds schema byte quota"))?;
        if points.len() != engineering.points.len()
            || points
                .iter()
                .any(|target| target.point_index >= catalog.points.len())
        {
            return Err(config_error("report projection point catalog changed"));
        }
        Ok(Self {
            member_shapes,
            by_member,
            points,
        })
    }

    pub(crate) fn point_count(&self) -> usize {
        self.points.len()
    }

    pub(crate) fn member_count(&self) -> usize {
        self.member_shapes.len()
    }

    pub(crate) fn validate_payload(&self, report: &report::Report<'_>) -> DriverResult<()> {
        if self.member_shapes.len() != report.member_count {
            return Err(config_error("verified report member type count changed"));
        }
        for member in &report.members {
            let shape = self
                .member_shapes
                .get(member.index)
                .ok_or_else(|| config_error("report member index exceeds verified type count"))?;
            if let AccessResult::Success(value) = &member.value {
                shape.shape()?.validate(value).map_err(|cause| {
                    ng_gateway_sdk::error::DriverError::CodecError(cause.to_string())
                })?;
            }
        }
        Ok(())
    }

    pub(crate) fn stage(
        &self,
        reports: &[report::Report<'_>],
        decisions: &[Decision],
        received: DateTime<Utc>,
        staged: &mut StagedFields,
        catalog: &MmsCatalog,
    ) -> DriverResult<()> {
        let mut decisions = decisions.iter();
        for report in reports {
            self.validate_payload(report)?;
            let protocol_time = report
                .time_of_entry
                .map(mapping::report_time_of_entry)
                .transpose()?;
            for member in &report.members {
                let decision = decisions
                    .next()
                    .ok_or_else(|| error("report order decision count is short"))?;
                if decision.member_index != member.index {
                    return Err(error("report order decision/member mismatch"));
                }
                if decision.disposition != Disposition::Use {
                    continue;
                }
                let AccessResult::Success(data) = &member.value else {
                    return Err(error("order accepted a failed report member"));
                };
                for target in &self.by_member[member.index] {
                    let point_index = self.points[target.point_slot].point_index;
                    let point = &catalog.points[point_index];
                    let data = mapping::at(data, &target.path)?;
                    if staged.points[target.point_slot].received_time.is_none() {
                        staged.touched.push(target.point_slot);
                    }
                    let previous = &staged.points[target.point_slot];
                    match target.kind {
                        FieldKind::Value => {
                            let value = mapping::sample_value(point, data)?;
                            let old = previous.value.as_ref().map_or(0, value_bytes);
                            staged.replace_charge(old, value_bytes(&value))?;
                            staged.points[target.point_slot].value = Some(value);
                        }
                        FieldKind::Quality => {
                            let quality = mapping::source_quality(data)?;
                            let old = previous.quality.as_ref().map_or(0, quality_bytes);
                            staged.replace_charge(old, quality_bytes(&quality))?;
                            staged.points[target.point_slot].quality = Some(quality);
                        }
                        FieldKind::Time => {
                            let (time, quality) = mapping::source_time(data)?;
                            let source = SourceTimestamp {
                                time,
                                quality: Some(quality),
                            };
                            let old = previous.time.as_ref().map_or(0, time_bytes);
                            staged.replace_charge(old, time_bytes(&source))?;
                            staged.points[target.point_slot].time = Some(source);
                        }
                    }
                    staged.points[target.point_slot].protocol_time = protocol_time;
                    staged.points[target.point_slot].received_time = Some(received);
                }
            }
        }
        if decisions.next().is_some() {
            return Err(error("report order decision count is long"));
        }
        Ok(())
    }

    /// Move only fields observed in this logical report into host-owned patches.
    /// The descriptor workspace is reused without retaining any latest values.
    pub(crate) fn take_patches(
        &self,
        staged: &mut StagedFields,
        catalog: &MmsCatalog,
        generation: IngressGeneration,
        source_epoch: u64,
    ) -> DriverResult<Vec<PointPatch>> {
        if source_epoch == 0 || staged.points.len() != self.points.len() {
            return Err(config_error(
                "report patch source or point count is invalid",
            ));
        }
        let descriptors = staged
            .touched
            .len()
            .checked_mul(size_of::<PointPatch>())
            .ok_or_else(|| error("report patch byte charge overflow"))?;
        if staged
            .retained_bytes
            .checked_add(descriptors)
            .is_none_or(|total| total > staged.max_bytes)
        {
            return Err(error("report patch descriptors exceed byte quota"));
        }
        let mut patches = Vec::new();
        patches
            .try_reserve_exact(staged.touched.len())
            .map_err(|cause| error(format!("report patch allocation failed: {cause}")))?;
        let allocated = patches
            .capacity()
            .checked_mul(size_of::<PointPatch>())
            .and_then(|bytes| staged.retained_bytes.checked_add(bytes))
            .ok_or_else(|| error("report patch byte charge overflow"))?;
        if allocated > staged.max_bytes {
            return Err(error("report patch allocation exceeds byte quota"));
        }
        for slot in staged.touched.drain(..) {
            let point = &catalog.points[self.points[slot].point_index];
            let fields = std::mem::take(&mut staged.points[slot]);
            let received_time = fields
                .received_time
                .ok_or_else(|| error("touched report point lacks receipt time"))?;
            patches.push(PointPatch {
                device_id: point.device_id,
                point_id: point.id,
                point_key: Arc::clone(&point.key),
                value: fields.value,
                source_quality: fields.quality,
                source_time: fields.time.map(SourceTimeUpdate::Provided).or_else(|| {
                    (!self.points[slot].time_required)
                        .then_some(SourceTimeUpdate::Unavailable(SourceTimeStatus::NotBound))
                }),
                protocol_time: fields.protocol_time.map(|time| ProtocolTimestamp {
                    kind: ProtocolTimeKind::ReportCreated,
                    time,
                }),
                received_time,
                origin: mapping::origin(point, generation, Some(source_epoch)),
            });
        }
        staged.retained_bytes = staged.descriptor_bytes;
        Ok(patches)
    }

    pub(crate) fn baseline_samples(
        &self,
        staged: StagedFields,
        catalog: &MmsCatalog,
        generation: IngressGeneration,
        source_epoch: u64,
    ) -> DriverResult<Vec<(usize, PointSample)>> {
        if source_epoch == 0 || staged.points.len() != self.points.len() {
            return Err(config_error("GI point baseline source or count is invalid"));
        }
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(self.points.len())
            .map_err(|cause| error(format!("GI baseline allocation failed: {cause}")))?;
        for (target, staged) in self.points.iter().zip(staged.points) {
            let point = &catalog.points[target.point_index];
            let value = staged.value.ok_or_else(|| {
                config_error(format!("Point {} GI baseline lacks value", point.id))
            })?;
            let received = staged.received_time.ok_or_else(|| {
                config_error(format!("Point {} GI baseline lacks receipt time", point.id))
            })?;
            if target.quality_required && staged.quality.is_none() {
                return Err(config_error(format!(
                    "Point {} GI baseline lacks quality",
                    point.id
                )));
            }
            if target.time_required && staged.time.is_none() {
                return Err(config_error(format!(
                    "Point {} GI baseline lacks source time",
                    point.id
                )));
            }
            let mut sample =
                PointSample::observed(point.id, Arc::clone(&point.key), value, received);
            sample.origin = mapping::origin(point, generation, Some(source_epoch));
            sample.source_quality = staged.quality.unwrap_or_default();
            sample.source_time_status = SourceTimeStatus::NotBound;
            if let Some(source) = staged.time {
                sample.source_time = Some(source.time);
                sample.source_time_status = SourceTimeStatus::Provided;
                sample.time_quality = source.quality;
            }
            sample.protocol_time = staged.protocol_time.map(|time| ProtocolTimestamp {
                kind: ProtocolTimeKind::ReportCreated,
                time,
            });
            samples.push((target.point_index, sample));
        }
        Ok(samples)
    }
}
