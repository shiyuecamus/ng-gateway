//! Pre-admitted borrowed logical aliases and distinct physical scalar targets.

use super::invalid;
use crate::types::{EthernetIpDevice, EthernetIpPoint};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{
    collection::CollectionContext,
    error::{DriverError, DriverResult},
    southward::{CollectItem, RuntimePoint},
};
use rust_ethernet_ip::client::ReadTarget;
use std::{alloc::Layout, ops::Range};

/// One physical observation owns a contiguous range of logical aliases.
pub(super) struct Group<'a> {
    pub(super) first: &'a EthernetIpPoint,
    pub(super) aliases: Range<usize>,
}

/// Every planning allocation retires before its original aggregate byte admission.
pub(super) struct Plan<'a> {
    pub(super) points: Vec<&'a EthernetIpPoint>,
    pub(super) groups: Vec<Group<'a>>,
    pub(super) types: Vec<Vec<u16>>,
    /// Last field: no borrowed route vector survives its charge.
    lease: ByteLease,
}

impl<'a> Plan<'a> {
    /// Measure and admit route descriptors before retaining any logical point.
    pub(super) fn new(
        items: &'a [CollectItem],
        context: &CollectionContext,
        channel: i32,
        max_points: usize,
        limit: usize,
        budget: &ByteBudget,
    ) -> DriverResult<Self> {
        let mut count = 0usize;
        for (device, points) in items {
            context.remaining()?;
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
        if count == 0 {
            return Err(invalid("empty collection"));
        }
        let bytes = array_bytes::<&EthernetIpPoint>(count)?;
        if bytes > limit {
            return Err(capacity("CIP planning bytes"));
        }
        let lease = budget
            .reserve(bytes)
            .ok_or_else(|| capacity("shared CIP pending ingress"))?;
        let mut plan = Self {
            points: Vec::new(),
            groups: Vec::new(),
            types: Vec::new(),
            lease,
        };
        reserve_exact(&mut plan.points, count)?;
        for (_, points) in items {
            for point in points.iter() {
                if plan.points.len() == count {
                    return Err(invalid("collection cardinality changed"));
                }
                plan.points.push(
                    point
                        .downcast_ref::<EthernetIpPoint>()
                        .ok_or_else(|| invalid("foreign point type"))?,
                );
            }
        }
        if plan.points.len() != count {
            return Err(invalid("collection cardinality changed"));
        }
        plan.points.sort_unstable_by_key(|point| point.id);
        if plan.points.windows(2).any(|pair| pair[0].id == pair[1].id) {
            return Err(invalid("duplicate point identity"));
        }
        plan.points.sort_unstable_by(|left, right| {
            left.target
                .address
                .path()
                .cmp(right.target.address.path())
                .then(left.id.cmp(&right.id))
        });
        let groups = plan
            .points
            .iter()
            .enumerate()
            .filter(|(index, point)| {
                *index == 0
                    || plan.points[*index - 1].target.address.path() != point.target.address.path()
            })
            .count();
        let descriptors = array_bytes::<Vec<u16>>(groups)?;
        let type_count = groups
            .checked_mul(16)
            .ok_or_else(|| capacity("CIP planning types"))?;
        let type_bytes = array_bytes::<u16>(type_count)?;
        let additional = array_bytes::<Group<'_>>(groups)?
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
            let first = plan.points[start];
            let mut end = start + 1;
            let mut storage = Vec::new();
            reserve_exact(&mut storage, 16)?;
            storage.extend_from_slice(&first.target.read_types);
            while end < plan.points.len()
                && plan.points[end].target.address.path() == first.target.address.path()
            {
                for kind in &plan.points[end].target.read_types {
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
                first,
                aliases: start..end,
            });
            plan.types.push(storage);
            start = end;
        }
        context.remaining()?;
        Ok(plan)
    }

    pub(super) fn target(&self, index: usize, value_bytes: usize) -> DriverResult<ReadTarget<'_>> {
        Ok(ReadTarget {
            tag_name: self.groups[index].first.target.address.name(),
            accepted_types: &self.types[index],
            value_bytes: ReadTarget::receiving_bytes(&self.types[index], value_bytes)
                .map_err(|error| invalid(&error.to_string()))?,
            text: self.points[self.groups[index].aliases.clone()]
                .iter()
                .any(|point| {
                    point.wire_data_type() == ng_gateway_sdk::southward::types::DataType::String
                }),
            binary: self.points[self.groups[index].aliases.clone()]
                .iter()
                .any(|point| {
                    point.wire_data_type() == ng_gateway_sdk::southward::types::DataType::Binary
                }),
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
