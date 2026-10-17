//! Immutable original address routing. Every configured alias retains its own SDK projection.

use crate::types::{Dnp3Device, Dnp3Point, Dnp3PointGroup, PointMeta};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{model::SouthwardInitContext, RuntimePoint},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// One admitted topology is replaced as a whole with its producer generation.
pub(crate) struct Points {
    by_address: HashMap<(Dnp3PointGroup, u16), Arc<[PointMeta]>>,
}
impl Points {
    /// Validate identities before native association setup, then freeze complete alias lists.
    pub fn from_context(ctx: &SouthwardInitContext, limit: usize) -> DriverResult<Self> {
        let mut addresses: HashMap<(Dnp3PointGroup, u16), Vec<PointMeta>> = HashMap::new();
        let mut seen = HashSet::new();
        let mut devices = HashSet::new();
        for device in &ctx.devices {
            let device = device
                .downcast_ref::<Dnp3Device>()
                .ok_or_else(|| invalid("device has another runtime type"))?;
            if device.id <= 0 || device.channel_id != ctx.channel_id || !devices.insert(device.id) {
                return Err(invalid("invalid, duplicate or foreign device identity"));
            }
            let name: Arc<str> = Arc::from(device.device_name.as_str());
            if let Some(points) = ctx.points_by_device.get(&device.id) {
                for point in points {
                    let point = point
                        .downcast_ref::<Dnp3Point>()
                        .ok_or_else(|| invalid("point has another runtime type"))?;
                    if point.id <= 0 || point.device_id != device.id || !seen.insert(point.id) {
                        return Err(invalid("invalid, duplicate or foreign point identity"));
                    }
                    if seen.len() > limit {
                        return Err(DriverError::ResourceExhausted {
                            resource: "DNP3 configured point projections".into(),
                        });
                    }
                    if !point.readable() {
                        continue;
                    }
                    addresses
                        .entry((point.group, point.index))
                        .or_default()
                        .push(PointMeta {
                            point_id: point.id,
                            key: Arc::from(point.key.as_str()),
                            data_type: point.wire_data_type(),
                            transform: point.transform,
                            kind: point.r#type,
                            device_id: device.id,
                            device_name: Arc::clone(&name),
                        });
                }
            }
        }
        if ctx.points_by_device.keys().any(|id| !devices.contains(id)) {
            return Err(invalid(
                "points reference a device outside this channel topology",
            ));
        }
        let by_address = addresses
            .into_iter()
            .map(|(address, mut values)| {
                values.sort_unstable_by_key(|value| value.point_id);
                (address, Arc::from(values))
            })
            .collect();
        Ok(Self { by_address })
    }
    /// Borrow every projection for one original native measurement, without locks or cloning.
    pub fn projections(&self, group: Dnp3PointGroup, index: u16) -> &[PointMeta] {
        self.by_address
            .get(&(group, index))
            .map_or(&[], AsRef::as_ref)
    }
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ConfigurationError(format!("DNP3 point topology: {reason}"))
}
