//! One immutable local mapping for each admitted IEC 104 association.
//! All device requests and protocol timers remain owned by the original session.

use super::{pack_key, CaSnapshot, Iec104Handle, PointMeta};
use crate::types::{Iec104Channel, Iec104Device, Iec104Point};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    error::{DriverError, DriverResult},
    southward::{commissioning::ReadExtension, RuntimeDevice, RuntimePoint},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::Instant,
};

pub(crate) struct Mapping {
    pub(super) stations: HashMap<u16, CaSnapshot>,
    devices: HashMap<i32, (u16, Arc<str>)>,
    _credit: ByteLease,
}

impl Mapping {
    pub(crate) fn build(
        devices: &[Arc<dyn RuntimeDevice>],
        points: &HashMap<i32, Vec<Arc<dyn RuntimePoint>>>,
        budget: &ByteBudget,
    ) -> DriverResult<Self> {
        let mut credit = ByteLease::new(budget.clone());
        if !credit.grow(size_of::<Self>().saturating_add(devices.len().saturating_mul(512))) {
            return Err(DriverError::DataAdmission);
        }
        let mut mapping = Self {
            stations: HashMap::new(),
            devices: HashMap::new(),
            _credit: credit,
        };
        mapping
            .stations
            .try_reserve(devices.len())
            .map_err(|_| DriverError::DataAdmission)?;
        mapping
            .devices
            .try_reserve(devices.len())
            .map_err(|_| DriverError::DataAdmission)?;
        for device in devices {
            let d = device
                .downcast_ref::<Iec104Device>()
                .ok_or(DriverError::ServiceUnavailable)?;
            if !mapping._credit.grow(d.device_name.len().saturating_add(64)) {
                return Err(DriverError::DataAdmission);
            }
            let name = Arc::<str>::from(d.device_name.as_str());
            if mapping
                .devices
                .insert(d.id, (d.ca, Arc::clone(&name)))
                .is_some()
            {
                return Err(DriverError::ValidationError(
                    "duplicate IEC 104 device".into(),
                ));
            }
            let station = mapping.stations.entry(d.ca).or_default();
            for value in points.get(&d.id).into_iter().flatten() {
                let p = value
                    .downcast_ref::<Iec104Point>()
                    .ok_or(DriverError::ServiceUnavailable)?;
                if p.device_id != d.id {
                    return Err(DriverError::ValidationError("foreign station point".into()));
                }
                let Some(read) = p.read else { continue };
                if !mapping._credit.grow(
                    (size_of::<PointMeta>() + 16)
                        .saturating_mul(4)
                        .saturating_add(p.key.len() + 64),
                ) {
                    return Err(DriverError::DataAdmission);
                }
                let item = PointMeta {
                    point_id: p.id,
                    device_id: d.id,
                    device_name: Arc::clone(&name),
                    point_key: Arc::from(p.key.as_str()),
                    data_type: p.data_type,
                    transform: p.transform,
                    kind: p.r#type,
                    since: None,
                };
                station.insert(pack_key(read.ioa, read.type_id), item)?;
            }
        }
        Ok(mapping)
    }

    /// A late frame already admitted by I/O must not prove the first sample of a new point.
    fn compare(&mut self, prior: &Self, since: &Arc<OnceLock<Instant>>) -> DriverResult<()> {
        if prior.devices != self.devices || self.stations.len() != prior.stations.len() {
            return Err(DriverError::ValidationError(
                "the station set changed".into(),
            ));
        }
        let mut added = 0usize;
        let count = self
            .stations
            .values()
            .try_fold(0usize, |n, station| n.checked_add(station.points.len()))
            .ok_or(DriverError::DataAdmission)?;
        // The identity check is temporary and must fit with both live maps.
        let temporary_bytes = count
            .max(4)
            .checked_next_power_of_two()
            .and_then(|buckets| buckets.checked_mul(2 * (size_of::<i32>() + 1)))
            .and_then(|bytes| bytes.checked_add(32))
            .ok_or(DriverError::DataAdmission)?;
        let _temporary = self
            ._credit
            .budget()
            .reserve(temporary_bytes)
            .ok_or(DriverError::DataAdmission)?;
        let mut ids = HashSet::new();
        ids.try_reserve(count)
            .map_err(|_| DriverError::DataAdmission)?;
        for (ca, station) in &mut self.stations {
            let old = prior
                .stations
                .get(ca)
                .ok_or(DriverError::ServiceUnavailable)?;
            let mut preserved = 0;
            for (key, item) in &mut station.points {
                if !ids.insert(item.point_id) {
                    return Err(DriverError::ValidationError(
                        "duplicate point identity".into(),
                    ));
                }
                if let Some(previous) = old.points.get(key) {
                    item.since.clone_from(&previous.since);
                    if item != previous {
                        return Err(DriverError::ValidationError(
                            "an existing read mapping changed".into(),
                        ));
                    }
                    preserved += 1;
                } else {
                    added += 1;
                    item.since = Some(Arc::clone(since));
                }
            }
            if preserved != old.points.len() {
                return Err(DriverError::ValidationError(
                    "the projection removes an installed read".into(),
                ));
            }
        }
        if added == 0 {
            return Err(DriverError::ValidationError("no new read mapping".into()));
        }
        Ok(())
    }
}

impl Iec104Handle {
    /// Existing ASDUs complete on the previous map. Only the final host root
    /// publication and pointer swap are serialized with the application consumer.
    pub(super) fn install_mapping(
        &self,
        extension: ReadExtension<'_>,
        publish: &mut dyn FnMut() -> DriverResult<()>,
    ) -> DriverResult<()> {
        let channel = extension
            .channel
            .downcast_ref::<Iec104Channel>()
            .ok_or(DriverError::ServiceUnavailable)?;
        if channel != self.inner.as_ref() {
            return Err(DriverError::ValidationError(
                "IEC 104 connection changed".into(),
            ));
        }
        let previous = Arc::clone(&self.mapping.read());
        let mut next = Mapping::build(extension.devices, extension.points, extension.model_budget)?;
        let since = Arc::new(OnceLock::new());
        next.compare(&previous, &since)?;
        let next = Arc::new(next);
        let mut current = self.mapping.write();
        if !Arc::ptr_eq(&previous, &current)
            || self.ingress.generation().ok() != Some(extension.expected)
            || self
                .session
                .load()
                .as_ref()
                .is_none_or(|s| s.generation != extension.expected)
        {
            return Err(DriverError::ServiceUnavailable);
        }
        publish()?;
        // The cell has no external writer. Its instant and the new map become visible together.
        since.get_or_init(Instant::now);
        *current = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::converter::Iec104Converter;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::{
        southward::{
            model::{DeviceModel, PointModel},
            types::{AccessMode, DataPointType, Status},
        },
        supervision::converter::SouthwardModelConverter,
        transform::Transform,
    };
    use serde_json::json;
    use std::error::Error;

    #[test]
    fn staged_mapping_and_final_old_reader_own_independent_model_credit(
    ) -> Result<(), Box<dyn Error>> {
        let devices = [Iec104Converter.convert_runtime_device(DeviceModel {
            id: 2,
            channel_id: 3,
            device_name: "station".into(),
            device_type: "test".into(),
            status: Status::Enabled,
            driver_config: Some(json!({"ca":4660})),
        })?];
        let mut points = HashMap::from([(2, Vec::new())]);
        let make = |id| {
            Iec104Converter.convert_runtime_point(PointModel {
                id,
                device_id: 2,
                name: format!("Signal {id}"),
                key: format!("p_{id}"),
                r#type: DataPointType::Telemetry,
                data_type: DataType::Float64,
                access_mode: AccessMode::Read,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                driver_config: json!({"ioa":id,"typeId":11}),
            })
        };
        for id in 1..=500 {
            points.entry(2).or_default().push(make(id)?);
        }
        let models = ByteBudget::try_new(2 * 1024 * 1024)?;
        let overhead = models.used_bytes();
        let old = Arc::new(Mapping::build(&devices, &points, &models)?);
        let reader = Arc::clone(&old);
        let occupied = models.used_bytes() - overhead;
        assert!(occupied > 500 * size_of::<PointMeta>());
        let short = ByteBudget::try_new(overhead + occupied - 1)?;
        assert!(matches!(
            Mapping::build(&devices, &points, &short),
            Err(DriverError::DataAdmission)
        ));
        assert_eq!(short.used_bytes(), overhead);
        points
            .entry(2)
            .or_default()
            .extend([make(501)?, make(502)?]);
        for _ in 0..4 {
            let staged = Mapping::build(&devices, &points, &models)?;
            assert!(models.used_bytes() - overhead > occupied * 2);
            drop(staged);
            assert_eq!(models.used_bytes(), occupied + overhead);
        }
        let mut staged = Mapping::build(&devices, &points, &models)?;
        let before_switch = models.used_bytes();
        let since = Arc::new(OnceLock::new());
        staged.compare(&old, &since)?;
        drop(old);
        assert_eq!(models.used_bytes(), before_switch);
        assert_eq!(reader.stations[&4660].points.len(), 500);
        assert_eq!(staged.stations[&4660].points.len(), 502);
        drop(reader);
        assert_eq!(models.used_bytes(), before_switch - occupied);
        drop(staged);
        assert_eq!(models.used_bytes(), overhead);
        Ok(())
    }
}
