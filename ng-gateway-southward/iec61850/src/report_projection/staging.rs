//! Admission before constructing or replacing any owned report field.

use super::{
    config_error, error, FieldKind, FieldTarget, Material, ReportProjection, StagedFields,
    StagedPoint,
};
use crate::model::Point;
use ng_gateway_models::{
    sample::{RawQuality, SourceQuality},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteLease,
    error::{DriverError, DriverResult},
    ingress::SourceTimestamp,
};

use ng_proto_iec61850::mms::data::{BinaryTime, Data};
use std::{alloc::Layout, mem::size_of};

impl StagedFields {
    /// Admit both descriptor vectors before allocating or retaining any fields.
    pub(crate) fn new(projection: &ReportProjection) -> DriverResult<Self> {
        let count = projection.point_count();
        let descriptor_bytes = Layout::array::<StagedPoint>(count)
            .map_err(|_| report_capacity())?
            .size()
            .checked_add(
                Layout::array::<usize>(count)
                    .map_err(|_| report_capacity())?
                    .size(),
            )
            .and_then(|bytes| {
                bytes.checked_add(
                    Layout::array::<Material>(projection.material_count)
                        .ok()?
                        .size(),
                )
            })
            .and_then(|bytes| {
                bytes.checked_add(
                    Layout::array::<usize>(projection.material_count)
                        .ok()?
                        .size(),
                )
            })
            .filter(|bytes| *bytes <= projection.max_bytes)
            .ok_or_else(report_local_capacity)?;
        let lease = projection
            .pending_budget
            .reserve(descriptor_bytes)
            .ok_or_else(report_capacity)?;
        let mut staged = Self {
            points: Vec::new(),
            touched: Vec::new(),
            materials: Vec::new(),
            material_touched: Vec::new(),
            failed: false,
            descriptor_bytes,
            retained_bytes: descriptor_bytes,
            max_bytes: projection.max_bytes,
            lease,
        };
        staged
            .points
            .try_reserve_exact(count)
            .map_err(|_| report_capacity())?;
        staged
            .touched
            .try_reserve_exact(count)
            .map_err(|_| report_capacity())?;
        staged
            .materials
            .try_reserve_exact(projection.material_count)
            .map_err(|_| report_capacity())?;
        staged
            .material_touched
            .try_reserve_exact(projection.material_count)
            .map_err(|_| report_capacity())?;
        if staged.points.capacity() != count
            || staged.touched.capacity() != count
            || staged.materials.capacity() != projection.material_count
            || staged.material_touched.capacity() != projection.material_count
        {
            return Err(error(
                "report descriptor allocator capacity contract changed",
            ));
        }
        staged.points.resize_with(count, StagedPoint::default);
        staged
            .materials
            .resize_with(projection.material_count, Material::default);
        Ok(staged)
    }
}

/// Retained value backing, distinct from the simultaneous factory working bound.
pub(super) fn value_bytes(value: &NGValue) -> DriverResult<usize> {
    match value {
        NGValue::String(value) => report_arc_bytes(value.len()),
        NGValue::Binary(value) => value
            .len()
            .checked_add(4 * size_of::<usize>())
            .ok_or_else(report_capacity),
        _ => Ok(0),
    }
}
/// Raw protocol evidence retains both independently owned Arc layouts.
fn raw_bytes(raw: &RawQuality) -> DriverResult<usize> {
    report_arc_bytes(raw.protocol.len())?
        .checked_add(report_arc_bytes(raw.bytes.len())?)
        .ok_or_else(report_capacity)
}
/// Quality without raw evidence has no additional heap backing.
fn quality_bytes(value: &SourceQuality) -> DriverResult<usize> {
    value
        .raw
        .as_ref()
        .map(raw_bytes)
        .transpose()
        .map(|bytes| bytes.unwrap_or(0))
}
/// Source timestamp clock evidence shares the raw-quality ownership contract.
fn time_bytes(value: &SourceTimestamp) -> DriverResult<usize> {
    value
        .quality
        .as_ref()
        .and_then(|quality| quality.raw.as_ref())
        .map(raw_bytes)
        .transpose()
        .map(|bytes| bytes.unwrap_or(0))
}
/// Local maxBatchBytes admission is distinct from the global pending domain.
pub(super) fn report_local_capacity() -> DriverError {
    DriverError::ResourceExhausted {
        resource: "MMS report maxBatchBytes working memory".into(),
    }
}

/// A field factory result is kept behind the credit acquired before construction.
pub(super) enum FieldValue {
    /// Logical value, after the single configured transform.
    Value(NGValue),
    /// Original quality namespace and raw evidence.
    Quality(SourceQuality),
    /// Explicit source timestamp and clock evidence.
    Time(SourceTimestamp),
}

impl FieldValue {
    /// Count actual retained variable layouts, including Arc and Bytes headers.
    fn heap_bytes(&self) -> DriverResult<usize> {
        match self {
            Self::Value(value) => value_bytes(value),
            Self::Quality(value) => quality_bytes(value),
            Self::Time(value) => time_bytes(value),
        }
    }
}

/// Temporary fields retire before returning failed or unused factory credit.
struct PendingField<'a> {
    /// New variable payload, not yet attached to the persistent staging owner.
    value: Option<FieldValue>,
    /// Exclusive lease access while one field factory executes.
    lease: &'a mut ByteLease,
    /// Charge to retain after temporary data is destroyed.
    before: usize,
}

impl Drop for PendingField<'_> {
    fn drop(&mut self) {
        drop(self.value.take());
        self.lease.shrink_to(self.before);
    }
}

impl StagedFields {
    /// Replace one observed field after admitting simultaneous old and new data.
    pub(super) fn replace_with<F>(
        &mut self,
        slot: usize,
        kind: FieldKind,
        maximum: usize,
        make: F,
    ) -> DriverResult<()>
    where
        F: FnOnce() -> DriverResult<FieldValue>,
    {
        if self.failed {
            return Err(error("report alias staging already failed"));
        }
        if self
            .retained_bytes
            .checked_add(maximum)
            .is_none_or(|bytes| bytes > self.max_bytes)
        {
            return Err(report_local_capacity());
        }
        let before = self.lease.bytes();
        if !self.lease.grow(maximum) {
            return Err(report_capacity());
        }
        let mut pending = PendingField {
            value: None,
            lease: &mut self.lease,
            before,
        };
        pending.value = Some(make()?);
        let new = pending
            .value
            .as_ref()
            .ok_or_else(|| error("report factory omitted its field"))?
            .heap_bytes()?;
        if new > maximum {
            return Err(error("report field exceeded its admitted working layout"));
        }
        let point = self
            .points
            .get_mut(slot)
            .ok_or_else(|| error("report staging slot is absent"))?;
        let old = match kind {
            FieldKind::Value => point
                .value
                .as_ref()
                .map(value_bytes)
                .transpose()?
                .unwrap_or(0),
            FieldKind::Quality => point
                .quality
                .as_ref()
                .map(quality_bytes)
                .transpose()?
                .unwrap_or(0),
            FieldKind::Time => point
                .time
                .as_ref()
                .map(time_bytes)
                .transpose()?
                .unwrap_or(0),
        };
        let retained = self
            .retained_bytes
            .checked_sub(old)
            .and_then(|bytes| bytes.checked_add(new))
            .ok_or_else(|| error("report field retained-byte accounting overflow"))?;
        let charge = before
            .checked_sub(old)
            .and_then(|bytes| bytes.checked_add(new))
            .ok_or_else(|| error("report field lease accounting overflow"))?;
        let value = pending
            .value
            .take()
            .ok_or_else(|| error("report admitted field disappeared"))?;
        match (kind, value) {
            (FieldKind::Value, FieldValue::Value(value)) => drop(point.value.replace(value)),
            (FieldKind::Quality, FieldValue::Quality(value)) => drop(point.quality.replace(value)),
            (FieldKind::Time, FieldValue::Time(value)) => drop(point.time.replace(value)),
            _ => return Err(error("report factory changed its declared field kind")),
        }
        self.retained_bytes = retained;
        pending.before = charge;
        Ok(())
    }
}

/// Checked retained Arc payload layout under this release's Global allocator contract.
pub(super) fn report_arc_bytes(length: usize) -> DriverResult<usize> {
    Layout::new::<[usize; 2]>()
        .extend(Layout::array::<u8>(length).map_err(|_| report_capacity())?)
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| report_capacity())
}

/// The global pending domain could not admit the complete report working footprint.
pub(super) fn report_capacity() -> DriverError {
    DriverError::ResourceExhausted {
        resource: "MMS report pending ingress bytes".into(),
    }
}

impl FieldTarget {
    /// Bound the native-to-logical factory before it allocates any variable data.
    pub(super) fn working_bytes(&self, point: &Point, data: &Data<'_>) -> DriverResult<usize> {
        match self.kind {
            FieldKind::Value => match data {
                Data::VisibleString(value) | Data::MmsString(value) => {
                    report_arc_bytes(value.len())
                }
                Data::OctetString(value) => report_binary_working_bytes(value.len()),
                Data::BitString(value) => report_binary_working_bytes(
                    value
                        .as_bits()
                        .map_err(|cause| config_error(cause.to_string()))?
                        .bytes()
                        .len()
                        .checked_add(1)
                        .ok_or_else(report_capacity)?,
                ),
                Data::BinaryTime(BinaryTime::TimeOnly(_)) => report_binary_working_bytes(4),
                Data::BinaryTime(BinaryTime::TimeAndDate(_)) => report_binary_working_bytes(6),
                Data::UtcTime(_) if point.data_type == DataType::Binary => {
                    report_binary_working_bytes(8)
                }
                _ => Ok(0),
            },
            FieldKind::Quality => {
                let Data::BitString(bits) = data else {
                    return Err(config_error("quality field changed type"));
                };
                let bytes = bits
                    .as_bits()
                    .map_err(|cause| config_error(cause.to_string()))?
                    .bytes()
                    .len();
                report_arc_bytes("iec61850.quality".len())?
                    .checked_add(report_arc_bytes(bytes)?)
                    .ok_or_else(report_capacity)
            }
            FieldKind::Time => report_arc_bytes("iec61850.timeQuality".len())?
                .checked_add(report_arc_bytes(1)?)
                .ok_or_else(report_capacity),
        }
    }
}

/// Simultaneous wire buffer and final logical binary backing, including control data.
fn report_binary_working_bytes(length: usize) -> DriverResult<usize> {
    length
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(4 * size_of::<usize>()))
        .ok_or_else(report_capacity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_projection::PointTarget;
    use ng_gateway_sdk::admission::ByteBudget;
    use std::{
        error::Error as StdError,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    /// Configuration descriptors are outside the report's variable staging scope.
    fn projection(budget: ByteBudget) -> ReportProjection {
        ReportProjection {
            member_shapes: Vec::new(),
            by_member: Vec::new(),
            points: vec![PointTarget {
                point_index: 0,
                quality_required: false,
                time_required: false,
            }],
            pending_budget: budget,
            max_bytes: 4096,
            material_count: 0,
        }
    }

    /// A zero global domain cannot allocate even fixed descriptor vectors.
    #[test]
    fn global_quota_denies_descriptors_before_any_field_factory() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        assert!(matches!(
            StagedFields::new(&projection(budget.clone())),
            Err(DriverError::ResourceExhausted { .. })
        ));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }

    /// Replacement needs simultaneous old and new credit, not merely the net delta.
    #[test]
    fn denied_and_failed_field_factories_preserve_old_value_and_exact_credit(
    ) -> Result<(), Box<dyn StdError>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut staged = StagedFields::new(&projection(budget.clone()))?;
        let descriptors = budget.used_bytes();
        let calls = AtomicUsize::new(0);
        let maximum = report_arc_bytes(7)?;
        let occupied = budget
            .reserve(budget.limit() - descriptors)
            .ok_or("remaining staging quota")?;
        assert!(matches!(
            staged.replace_with(0, FieldKind::Value, maximum, || {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(FieldValue::Value(NGValue::String(Arc::from("first"))))
            }),
            Err(DriverError::ResourceExhausted { .. })
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        drop(occupied);
        staged.replace_with(0, FieldKind::Value, maximum, || {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(FieldValue::Value(NGValue::String(Arc::from("first"))))
        })?;
        let retained = descriptors + report_arc_bytes(5)?;
        assert_eq!(budget.used_bytes(), retained);
        let occupied = budget
            .reserve(budget.limit() - retained)
            .ok_or("replacement quota")?;
        assert!(matches!(
            staged.replace_with(0, FieldKind::Value, maximum, || {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(FieldValue::Value(NGValue::String(Arc::from("changed"))))
            }),
            Err(DriverError::ResourceExhausted { .. })
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(
            matches!(&staged.points[0].value, Some(NGValue::String(value)) if value.as_ref() == "first")
        );
        drop(occupied);
        assert!(staged
            .replace_with(0, FieldKind::Value, maximum, || {
                assert_eq!(budget.used_bytes(), retained + maximum);
                Err(error("injected report factory failure"))
            })
            .is_err());
        assert_eq!(budget.used_bytes(), retained);
        assert!(
            matches!(&staged.points[0].value, Some(NGValue::String(value)) if value.as_ref() == "first")
        );
        staged.replace_with(0, FieldKind::Value, maximum, || {
            Ok(FieldValue::Value(NGValue::String(Arc::from("changed"))))
        })?;
        assert_eq!(budget.used_bytes(), descriptors + report_arc_bytes(7)?);
        drop(staged);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
