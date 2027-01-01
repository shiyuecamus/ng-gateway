//! Pre-admitted owned logical aliases and distinct physical scalar targets.

use super::invalid;
use crate::types::{EthernetIpDevice, EthernetIpPoint};
use ng_gateway_models::{collection::CollectionPlanCacheKey, value::data_type::DataType};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    collection::{
        compiled::{CompiledProtocolPlan, PlanLayout},
        plan::CollectionPlan,
    },
    error::{DriverError, DriverResult},
    southward::{CollectItem, RuntimePoint},
};
use rust_ethernet_ip::client::ReadTarget;
use std::{alloc::Layout, ops::Range, sync::Arc};

/// Bound once in canonical coverage order, then traversed in physical path order.
#[derive(Debug)]
pub(super) struct Alias {
    pub(super) point: Arc<EthernetIpPoint>,
    pub(super) ordinal: usize,
}

/// One physical observation owns a contiguous range of logical aliases.
#[derive(Debug)]
pub(super) struct Group {
    pub(super) aliases: Range<usize>,
}

/// Every planning allocation retires before its original aggregate byte admission.
#[derive(Debug)]
pub(super) struct Plan {
    cache_key: CollectionPlanCacheKey,
    pub(super) devices: Vec<(i32, Arc<str>)>,
    pub(super) points: Vec<Alias>,
    pub(super) groups: Vec<Group>,
    pub(super) types: Vec<Vec<u16>>,
    /// Last field: no owned route vector survives its charge.
    lease: ByteLease,
}

impl CompiledProtocolPlan for Plan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

impl Plan {
    /// Measure and admit route descriptors before retaining any logical point.
    pub(super) fn new(
        items: &[CollectItem],
        expected: &CollectionPlan,
        plan_key: CollectionPlanCacheKey,
        channel: i32,
        max_points: usize,
        limit: usize,
        budget: &ByteBudget,
    ) -> DriverResult<Self> {
        let mut count = 0usize;
        for (device, points) in items {
            let device = device
                .downcast_ref::<EthernetIpDevice>()
                .ok_or_else(|| invalid("foreign device type"))?;
            if device.channel_id != channel {
                return Err(invalid("foreign device channel"));
            }
            for point in points.iter() {
                let point = point
                    .downcast_ref::<EthernetIpPoint>()
                    .ok_or_else(|| invalid("foreign point type"))?;
                if point.device_id != device.id || !point.readable() {
                    return Err(invalid("invalid point identity/access"));
                }
                count = count
                    .checked_add(1)
                    .filter(|count| *count <= max_points)
                    .ok_or_else(|| capacity("CIP collection points"))?;
            }
        }
        if count != expected.points().len() {
            return Err(invalid("unexpected collection coverage"));
        }
        if count == 0 {
            return Err(invalid("empty collection"));
        }
        let bytes = PlanLayout::devices::<Self>(items)
            .array::<Alias>(count)
            .bytes()?;
        if bytes > limit {
            return Err(capacity("CIP planning bytes"));
        }
        let lease = budget
            .reserve(bytes)
            .ok_or_else(|| capacity("shared CIP pending ingress"))?;
        let mut plan = Self {
            cache_key: plan_key,
            devices: Vec::new(),
            points: Vec::new(),
            groups: Vec::new(),
            types: Vec::new(),
            lease,
        };
        reserve_exact(&mut plan.devices, items.len())?;
        reserve_exact(&mut plan.points, count)?;
        for (device, points) in items {
            let device = device
                .downcast_ref::<EthernetIpDevice>()
                .ok_or_else(|| invalid("foreign device type"))?;
            plan.devices
                .push((device.id, Arc::from(device.device_name.as_str())));
            for point in points.iter() {
                if plan.points.len() == count {
                    return Err(invalid("collection cardinality changed"));
                }
                plan.points.push(Alias {
                    ordinal: 0,
                    point: Arc::clone(point)
                        .downcast_arc::<EthernetIpPoint>()
                        .map_err(|_| invalid("foreign point type"))?,
                });
            }
        }
        if plan.points.len() != count {
            return Err(invalid("collection cardinality changed"));
        }
        plan.points.sort_unstable_by_key(|alias| alias.point.id);
        for (ordinal, (alias, entry)) in plan.points.iter_mut().zip(expected.points()).enumerate() {
            let point = &alias.point;
            if point.id != entry.point_id
                || point.device_id != entry.device_id
                || point.r#type() != entry.kind
                || point.snapshot_scope() != entry.scope
                || point.key() != entry.point_key.as_ref()
            {
                return Err(invalid(
                    "physical alias differs from original collection coverage",
                ));
            }
            alias.ordinal = ordinal;
        }
        plan.points.sort_unstable_by(|left, right| {
            left.point
                .target
                .address
                .path()
                .cmp(right.point.target.address.path())
                .then(left.ordinal.cmp(&right.ordinal))
        });
        let groups = plan
            .points
            .chunk_by(|left, right| {
                left.point.target.address.path() == right.point.target.address.path()
            })
            .count();
        let descriptors = array_bytes::<Vec<u16>>(groups)?;
        let type_count = groups
            .checked_mul(16)
            .ok_or_else(|| capacity("CIP planning types"))?;
        let type_bytes = array_bytes::<u16>(type_count)?;
        let additional = array_bytes::<Group>(groups)?
            .checked_add(descriptors)
            .and_then(|bytes| bytes.checked_add(type_bytes))
            .ok_or_else(|| capacity("CIP planning bytes"))?;
        if bytes
            .checked_add(additional)
            .is_none_or(|bytes| bytes > limit)
        {
            return Err(capacity("CIP planning bytes"));
        }
        if !plan.lease.grow(additional) {
            return Err(capacity("shared CIP pending ingress"));
        }
        reserve_exact(&mut plan.groups, groups)?;
        reserve_exact(&mut plan.types, groups)?;
        let mut start = 0;
        while start < plan.points.len() {
            let first = &plan.points[start].point;
            let mut end = start + 1;
            let mut storage = Vec::new();
            reserve_exact(&mut storage, 16)?;
            storage.extend_from_slice(&first.target.read_types);
            while end < plan.points.len()
                && plan.points[end].point.target.address.path() == first.target.address.path()
            {
                for kind in &plan.points[end].point.target.read_types {
                    if !storage.contains(kind) {
                        if storage.len() == 16 {
                            return Err(invalid(
                                "native wire kind union exceeds supported contract",
                            ));
                        }
                        storage.push(*kind);
                    }
                }
                end += 1;
            }
            plan.groups.push(Group {
                aliases: start..end,
            });
            plan.types.push(storage);
            start = end;
        }
        Ok(plan)
    }

    pub(super) fn target(&self, index: usize, value_bytes: usize) -> DriverResult<ReadTarget<'_>> {
        Ok(ReadTarget {
            tag_name: self.points[self.groups[index].aliases.start]
                .point
                .target
                .address
                .name(),
            accepted_types: &self.types[index],
            value_bytes: ReadTarget::receiving_bytes(&self.types[index], value_bytes)
                .map_err(|error| invalid(&error.to_string()))?,
            text: self.points[self.groups[index].aliases.clone()]
                .iter()
                .any(|alias| alias.point.wire_data_type() == DataType::String),
            binary: self.points[self.groups[index].aliases.clone()]
                .iter()
                .any(|alias| alias.point.wire_data_type() == DataType::Binary),
        })
    }

    /// Current planning charge, including native verification until construction finishes.
    pub(super) fn bytes(&self) -> usize {
        self.lease.bytes()
    }
}

fn array_bytes<T>(count: usize) -> DriverResult<usize> {
    Layout::array::<T>(count)
        .map(|layout| layout.size())
        .map_err(|_| capacity("CIP planning bytes"))
}

fn reserve_exact<T>(values: &mut Vec<T>, count: usize) -> DriverResult<()> {
    values
        .try_reserve_exact(count)
        .map_err(|_| capacity("CIP planning bytes"))?;
    if values.capacity() != count {
        return Err(invalid("CIP planning capacity contract changed"));
    }
    Ok(())
}

fn capacity(resource: &str) -> DriverError {
    DriverError::ResourceExhausted {
        resource: resource.into(),
    }
}
