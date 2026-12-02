//! One admitted immutable variable backing for every physical report value group.

use super::{
    error,
    staging::{report_capacity, report_local_capacity, value_bytes},
    FieldTarget, MmsCatalog, PointTarget, StagedFields,
};
use crate::mapping;
use chrono::{DateTime, Utc};
use ng_gateway_models::value::NGValue;
use ng_gateway_sdk::{admission::ByteLease, error::DriverResult, southward::codec::ValueCodec};

use ng_proto_iec61850::mms::data::Data;
use std::sync::Arc;

/// A canonical physical body keeps its charge independently of alias count.
#[derive(Default)]
pub(super) struct Material {
    /// Owner retained while any staged or emitted alias can borrow the backing.
    pub(super) value: Option<NGValue>,
    /// Single retained body charge, excluding the fixed descriptor.
    pub(super) bytes: usize,
    /// A logical report may replace this group more than once.
    pub(super) touched: bool,
}

/// New wire data retires before failed or unused factory credit is returned.
struct PendingMaterial<'a> {
    /// Material is attached to staging only after a successful factory.
    value: Option<NGValue>,
    /// Exclusive quota access while constructing a physical value.
    lease: &'a mut ByteLease,
    /// Retained credit after temporary data is destroyed.
    before: usize,
}

impl Drop for PendingMaterial<'_> {
    fn drop(&mut self) {
        drop(self.value.take());
        self.lease.shrink_to(self.before);
    }
}

impl StagedFields {
    /// Decode one variable field, then apply each alias's own logical transform.
    /// Old and new bodies stay admitted until the complete alias group succeeds.
    pub(super) fn replace_material(
        &mut self,
        targets: &[FieldTarget],
        points: &[PointTarget],
        catalog: &MmsCatalog,
        data: &Data<'_>,
        received: DateTime<Utc>,
        protocol_time: Option<DateTime<Utc>>,
    ) -> DriverResult<()> {
        if self.failed {
            return Err(error("report alias staging already failed"));
        }
        let first = targets
            .first()
            .ok_or_else(|| error("report material group is empty"))?;
        let group = first
            .material
            .ok_or_else(|| error("report material identity is absent"))?;
        let old_bytes = self
            .materials
            .get(group)
            .ok_or_else(|| error("report material slot is absent"))?
            .bytes;
        if targets.iter().any(|target| target.material != Some(group)) {
            return Err(error("report material group crosses physical fields"));
        }
        let point = &catalog.points[points[first.point_slot].point_index];
        let maximum = first.working_bytes(point, data)?;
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
        let mut pending = PendingMaterial {
            value: None,
            lease: &mut self.lease,
            before,
        };
        pending.value = Some(mapping::scalar(data, point.data_type)?);
        let new_bytes = value_bytes(
            pending
                .value
                .as_ref()
                .ok_or_else(|| error("physical report value is absent"))?,
        )?;
        if new_bytes > maximum {
            return Err(error("physical report body exceeded factory admission"));
        }
        let both = self
            .retained_bytes
            .checked_add(new_bytes)
            .ok_or_else(report_capacity)?;
        let retained_with_new = before.checked_add(new_bytes).ok_or_else(report_capacity)?;
        let value = pending
            .value
            .take()
            .ok_or_else(|| error("physical report value disappeared"))?;
        pending.before = retained_with_new;
        drop(pending);
        let slot = &mut self.materials[group];
        let old = slot.value.replace(value);
        slot.bytes = new_bytes;
        if !slot.touched {
            slot.touched = true;
            self.material_touched.push(group);
        }
        self.retained_bytes = both;
        // A later failing alias must never expose a mixture of old/new fields.
        // On error both physical versions remain charged until staging destruction.
        self.failed = true;
        let material = self.materials[group]
            .value
            .as_ref()
            .ok_or_else(|| error("admitted report material is absent"))?;
        let mut uses = 0usize;
        for target in targets {
            let point = &catalog.points[points[target.point_slot].point_index];
            let value = ValueCodec::wire_to_logical_value(
                material,
                point.data_type,
                point.transform.resolve_logical_datatype(point.data_type),
                &point.transform,
            )?;
            let shared = match (material, &value) {
                (NGValue::String(owner), NGValue::String(value)) => Arc::ptr_eq(owner, value),
                (NGValue::Binary(owner), NGValue::Binary(value)) => {
                    owner.as_ptr() == value.as_ptr() && owner.len() == value.len()
                }
                _ => false,
            };
            if matches!(&value, NGValue::String(_) | NGValue::Binary(_)) && !shared {
                return Err(error("report alias created an unadmitted variable body"));
            }
            uses += usize::from(shared);
            let fields = &mut self.points[target.point_slot];
            if fields.received_time.is_none() {
                self.touched.push(target.point_slot);
            }
            fields.value = Some(value);
            fields.protocol_time = protocol_time;
            fields.received_time = Some(received);
        }
        drop(old);
        let retained = if uses == 0 {
            drop(self.materials[group].value.take());
            self.materials[group].bytes = 0;
            0
        } else {
            new_bytes
        };
        self.retained_bytes = both
            .checked_sub(old_bytes)
            .and_then(|bytes| bytes.checked_sub(new_bytes - retained))
            .ok_or_else(|| error("report physical body accounting underflow"))?;
        let charge = before
            .checked_sub(old_bytes)
            .and_then(|bytes| bytes.checked_add(retained))
            .ok_or_else(|| error("report physical lease accounting underflow"))?;
        if !self.lease.shrink_to(charge) {
            return Err(error("report physical lease cannot grow during completion"));
        }
        self.failed = false;
        Ok(())
    }
}
