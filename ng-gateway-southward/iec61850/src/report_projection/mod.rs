//! Exact data-set projection; owned staging and output are separate runtime responsibilities.

use report::Report;
mod material;
mod output;
mod staging;

use self::{material::Material, staging::FieldValue};
use crate::{
    association::error,
    config::{config_error, Limits},
    handle::{MmsCatalog, ReportEngineering},
    mapping::{self, MemberType},
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::SourceQuality,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    error::{DriverError, DriverResult},
    ingress::SourceTimestamp,
};

use ng_proto_iec61850::mms::{
    data::AccessResult,
    model::Step,
    report::{
        self,
        order::{Decision, Disposition},
    },
};
use std::mem::size_of;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    Value,
    Quality,
    Time,
}

struct FieldTarget {
    point_slot: usize,
    kind: FieldKind,
    path: Vec<usize>,
    /// Stable physical variable group, independent of logical alias count.
    material: Option<usize>,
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
    /// Original global report payload and descriptor budget.
    pending_budget: ByteBudget,
    /// Complete simultaneous report working limit.
    max_bytes: usize,
    /// Number of physical String/Binary selectors with independent backing.
    material_count: usize,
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
    /// One canonical body per compiled physical selector.
    materials: Vec<Material>,
    /// Only groups touched in this logical report need cleanup.
    material_touched: Vec<usize>,
    /// A failed alias group cannot produce partial host output.
    failed: bool,
    descriptor_bytes: usize,
    retained_bytes: usize,
    max_bytes: usize,
    /// Last field: descriptor and variable data retire before their credit.
    lease: ByteLease,
}

impl ReportProjection {
    pub(crate) fn compile(
        member_shapes: Vec<MemberType>,
        engineering: &ReportEngineering,
        catalog: &MmsCatalog,
        charged: &mut usize,
        limits: &Limits,
        pending_budget: ByteBudget,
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
                    .path(field.path.iter().map(Step::from))
                    .map_err(|cause| config_error(cause.to_string()))?;
                let target = FieldTarget {
                    point_slot,
                    kind,
                    path,
                    material: None,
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
        let mut material_count = 0usize;
        for targets in &mut by_member {
            let variable = |target: &FieldTarget| {
                if target.kind != FieldKind::Value {
                    return 0u8;
                }
                match catalog.points[points[target.point_slot].point_index].data_type {
                    DataType::String => 1,
                    DataType::Binary => 2,
                    _ => 0,
                }
            };
            targets.sort_unstable_by(|left, right| {
                left.path
                    .cmp(&right.path)
                    .then((left.kind as u8).cmp(&(right.kind as u8)))
                    .then(variable(left).cmp(&variable(right)))
                    .then(left.point_slot.cmp(&right.point_slot))
            });
            for index in 0..targets.len() {
                if variable(&targets[index]) == 0 {
                    continue;
                }
                let same = index > 0
                    && targets[index - 1].kind == targets[index].kind
                    && targets[index - 1].path == targets[index].path
                    && variable(&targets[index - 1]) == variable(&targets[index]);
                let group = if same {
                    targets[index - 1].material
                } else {
                    let group = material_count;
                    material_count = material_count
                        .checked_add(1)
                        .ok_or_else(|| config_error("report physical group count overflow"))?;
                    Some(group)
                };
                targets[index].material = group;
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
        let total = charged
            .checked_add(bytes)
            .ok_or_else(|| config_error("report projection byte charge overflow"))?;
        if total > limits.max_schema_bytes {
            return Err(config_error(format!("report projection exceeds schema byte quota (source {}, catalog {}, previous {}, projection {}, limit {})",engineering.source_index,catalog.metadata_bytes,*charged,bytes,limits.max_schema_bytes)));
        }
        *charged = total;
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
            pending_budget,
            max_bytes: limits.max_batch_bytes,
            material_count,
        })
    }

    pub(crate) fn point_count(&self) -> usize {
        self.points.len()
    }

    pub(crate) fn member_count(&self) -> usize {
        self.member_shapes.len()
    }

    pub(crate) fn validate_payload(&self, report: &Report<'_>) -> DriverResult<()> {
        if self.member_shapes.len() != report.member_count {
            return Err(config_error("verified report member type count changed"));
        }
        for member in &report.members {
            let shape = self
                .member_shapes
                .get(member.index)
                .ok_or_else(|| config_error("report member index exceeds verified type count"))?;
            if let AccessResult::Success(value) = &member.value {
                shape
                    .shape()?
                    .validate(value)
                    .map_err(|cause| DriverError::CodecError(cause.to_string()))?;
            }
        }
        Ok(())
    }

    pub(crate) fn stage(
        &self,
        reports: &[Report<'_>],
        decisions: &[Decision],
        received: DateTime<Utc>,
        staged: &mut StagedFields,
        catalog: &MmsCatalog,
    ) -> DriverResult<()> {
        if staged.failed {
            return Err(error("report alias staging already failed"));
        }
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
                let targets = &self.by_member[member.index];
                let mut offset = 0usize;
                while offset < targets.len() {
                    let target = &targets[offset];
                    if let Some(group) = target.material {
                        let count = targets[offset..]
                            .iter()
                            .take_while(|target| target.material == Some(group))
                            .count();
                        let selected = mapping::at(data, &target.path)?;
                        staged.replace_material(
                            &targets[offset..offset + count],
                            &self.points,
                            catalog,
                            selected,
                            received,
                            protocol_time,
                        )?;
                        offset += count;
                        continue;
                    }
                    let point_index = self.points[target.point_slot].point_index;
                    let point = &catalog.points[point_index];
                    let data = mapping::at(data, &target.path)?;
                    if staged.points[target.point_slot].received_time.is_none() {
                        staged.touched.push(target.point_slot);
                    }
                    let maximum = target.working_bytes(point, data)?;
                    staged.replace_with(target.point_slot, target.kind, maximum, || {
                        Ok(match target.kind {
                            FieldKind::Value => {
                                FieldValue::Value(mapping::sample_value(point, data)?)
                            }
                            FieldKind::Quality => {
                                FieldValue::Quality(mapping::source_quality(data)?)
                            }
                            FieldKind::Time => {
                                let (time, quality) = mapping::source_time(data)?;
                                FieldValue::Time(SourceTimestamp {
                                    time,
                                    quality: Some(quality),
                                })
                            }
                        })
                    })?;
                    staged.points[target.point_slot].protocol_time = protocol_time;
                    staged.points[target.point_slot].received_time = Some(received);
                    offset += 1;
                }
            }
        }
        if decisions.next().is_some() {
            return Err(error("report order decision count is long"));
        }
        Ok(())
    }
}
