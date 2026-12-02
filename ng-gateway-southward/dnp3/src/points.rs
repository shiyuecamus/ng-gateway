//! Immutable original address routing. Every configured alias retains its own SDK projection.

use crate::types::{Dnp3Device, Dnp3Point, Dnp3PointGroup};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{model::SouthwardInitContext, types::DataPointType, RuntimePoint},
    transform::Transform,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// One admitted topology is replaced as a whole with its producer generation.
pub(crate) struct Points {
    by_address: HashMap<(Dnp3PointGroup, u16), Arc<[Projections]>>,
    groups: Vec<Group>,
    projection_count: usize,
}

/// Complete alias fan-out into one envelope, known before its sample storage is allocated.
pub(crate) struct Projections {
    pub group: usize,
    pub points: Vec<PointMeta>,
}

/// One immutable device/kind envelope and its maximum sample cardinality.
pub(crate) struct Group {
    pub device_id: i32,
    pub name: Arc<str>,
    pub kind: DataPointType,
    pub samples: usize,
}

/// A configured projection with stable indices into one fragment's bounded storage.
pub(crate) struct PointMeta {
    pub point_id: i32,
    pub key: Arc<str>,
    pub data_type: DataType,
    pub transform: Transform,
    pub slot: usize,
}

impl PointMeta {
    /// Native wire type required by this configured projection.
    pub fn wire_data_type(&self) -> DataType {
        self.data_type
    }

    /// Resolve the configured logical projection without changing the native evidence.
    pub fn logical_data_type(&self) -> DataType {
        self.transform.resolve_logical_datatype(self.data_type)
    }
}

impl Points {
    /// Validate identities before native association setup, then freeze complete alias lists.
    pub fn from_context(ctx: &SouthwardInitContext, limit: usize) -> DriverResult<Self> {
        let mut addresses: HashMap<(Dnp3PointGroup, u16), Vec<(usize, PointMeta)>> = HashMap::new();
        let mut seen = HashSet::new();
        let mut devices = HashSet::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut projection_count = 0;
        for device in &ctx.devices {
            let device = device
                .downcast_ref::<Dnp3Device>()
                .ok_or_else(|| invalid("device has another runtime type"))?;
            if device.id <= 0 || device.channel_id != ctx.channel_id || !devices.insert(device.id) {
                return Err(invalid("invalid, duplicate or foreign device identity"));
            }
            let name: Arc<str> = Arc::from(device.device_name.as_str());
            let mut telemetry_group = None;
            let mut attribute_group = None;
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
                    let group = match point.r#type {
                        DataPointType::Telemetry => &mut telemetry_group,
                        DataPointType::Attribute => &mut attribute_group,
                    };
                    let group = *group.get_or_insert_with(|| {
                        let index = groups.len();
                        groups.push(Group {
                            device_id: device.id,
                            name: Arc::clone(&name),
                            kind: point.r#type,
                            samples: 0,
                        });
                        index
                    });
                    groups[group].samples += 1;
                    addresses
                        .entry((point.group, point.index))
                        .or_default()
                        .push((
                            group,
                            PointMeta {
                                point_id: point.id,
                                key: Arc::from(point.key.as_str()),
                                data_type: point.wire_data_type(),
                                transform: point.transform,
                                slot: projection_count,
                            },
                        ));
                    projection_count += 1;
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
                values.sort_unstable_by_key(|(group, value)| (*group, value.point_id));
                let mut projections: Vec<Projections> = Vec::new();
                for (group, point) in values {
                    match projections.last_mut() {
                        Some(projection) if projection.group == group => {
                            projection.points.push(point)
                        }
                        _ => projections.push(Projections {
                            group,
                            points: vec![point],
                        }),
                    }
                }
                (address, Arc::from(projections))
            })
            .collect();
        Ok(Self {
            by_address,
            groups,
            projection_count,
        })
    }
    /// Borrow every projection for one original native measurement, without locks or cloning.
    pub fn projections(&self, group: Dnp3PointGroup, index: u16) -> &[Projections] {
        self.by_address
            .get(&(group, index))
            .map_or(&[], AsRef::as_ref)
    }

    /// Immutable envelope plan; callback fragments store only dense positions.
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    /// Number of readable projections admitted in this association generation.
    pub fn projection_count(&self) -> usize {
        self.projection_count
    }
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ConfigurationError(format!("DNP3 point topology: {reason}"))
}
