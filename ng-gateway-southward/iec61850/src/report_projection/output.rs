//! GI and partial-report outputs keep the original staging credit through host receipt.

use super::{
    config_error, error,
    staging::{report_capacity, report_local_capacity},
    MmsCatalog, PointTarget, ReportProjection, StagedFields,
};
use crate::{mapping, observation::Signal};
use chrono::Utc;
use ng_gateway_models::sample::{
    time::{ProtocolTimeKind, ProtocolTimestamp, SourceTimeStatus},
    PointSample,
};
use ng_gateway_sdk::{
    error::DriverResult,
    ingress::{IngressGeneration, PointPatch, SourceTimeUpdate},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::types::DataPointType,
};
use std::{alloc::Layout, mem, sync::Arc};

/// Complete GI output retains the same field admission through host disposition.
pub(crate) struct Baseline {
    /// Published envelopes retire before their field/descriptor byte owner.
    data: Vec<NorthwardData>,
    /// Empty field descriptors and transferred payload credit stay together.
    staged: StagedFields,
}

impl Baseline {
    /// Borrow the admitted complete baseline without detaching its lease.
    pub(crate) fn data(&self) -> &[NorthwardData] {
        &self.data
    }
}

/// A patch output exclusively borrows its staging owner until host disposition.
pub(crate) struct Patches<'a> {
    /// All moved values retire before the staging charge is reset.
    data: Vec<PointPatch>,
    targets: &'a [PointTarget],
    catalog: &'a MmsCatalog,
    /// No subsequent report can reuse this scratch while its output is live.
    staged: &'a mut StagedFields,
}

impl Patches<'_> {
    /// Inspect patches while their original variable-payload admission is held.
    pub(crate) fn data(&self) -> &[PointPatch] {
        &self.data
    }

    /// After the receipt, borrow exactly the mapping that built each patch.
    /// The exclusive staging borrow keeps touched slots in emission order.
    pub(crate) fn observe(&self) {
        Signal::reports(
            &self.catalog.tap,
            self.data.iter().zip(self.staged.touched.iter().copied()),
            |slot| &self.catalog.points[self.targets[slot].point_index],
        );
    }
}

impl Drop for Patches<'_> {
    fn drop(&mut self) {
        // Free the vector allocation as well as every moved payload before credit.
        drop(mem::take(&mut self.data));
        for slot in self.staged.touched.drain(..) {
            drop(mem::take(&mut self.staged.points[slot]));
        }
        for group in self.staged.material_touched.drain(..) {
            drop(mem::take(&mut self.staged.materials[group]));
        }
        self.staged.retained_bytes = self.staged.descriptor_bytes;
        self.staged.lease.shrink_to(self.staged.descriptor_bytes);
    }
}

impl StagedFields {
    /// Admit simultaneous additional containers and source evidence before allocation.
    fn admit_extra(&mut self, bytes: usize) -> DriverResult<()> {
        let next = self
            .retained_bytes
            .checked_add(bytes)
            .filter(|next| *next <= self.max_bytes)
            .ok_or_else(report_local_capacity)?;
        if !self.lease.grow(bytes) {
            return Err(report_capacity());
        }
        self.retained_bytes = next;
        Ok(())
    }
}

impl ReportProjection {
    /// Move observed fields into patches without releasing their backing admission.
    pub(crate) fn take_patches<'a>(
        &'a self,
        staged: &'a mut StagedFields,
        catalog: &'a MmsCatalog,
        generation: IngressGeneration,
        source_epoch: u64,
    ) -> DriverResult<Patches<'a>> {
        if staged.failed || source_epoch == 0 || staged.points.len() != self.points.len() {
            return Err(config_error(
                "report patch source or point count is invalid",
            ));
        }
        let count = staged.touched.len();
        let bytes = Layout::array::<PointPatch>(count)
            .map_err(|_| report_capacity())?
            .size();
        staged.admit_extra(bytes)?;
        let mut output = Patches {
            data: Vec::new(),
            targets: &self.points,
            catalog,
            staged,
        };
        output
            .data
            .try_reserve_exact(count)
            .map_err(|_| report_capacity())?;
        if output.data.capacity() != count {
            return Err(error("report patch capacity contract changed"));
        }
        for index in 0..count {
            let slot = output.staged.touched[index];
            let target = &self.points[slot];
            let point = &catalog.points[target.point_index];
            let fields = mem::take(&mut output.staged.points[slot]);
            let received_time = fields
                .received_time
                .ok_or_else(|| error("touched report point lacks receipt time"))?;
            output.data.push(PointPatch {
                device_id: point.device_id,
                point_id: point.id,
                point_key: Arc::clone(&point.key),
                value: fields.value,
                source_quality: fields.quality,
                source_time: fields.time.map(SourceTimeUpdate::Provided).or_else(|| {
                    (!target.time_required)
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
        Ok(output)
    }

    /// Construct the final grouped GI output directly; no unowned intermediate
    /// sample vector or per-device map exists between staging and host receipt.
    pub(crate) fn baseline(
        &self,
        staged: StagedFields,
        catalog: &MmsCatalog,
        generation: IngressGeneration,
        source_epoch: u64,
    ) -> DriverResult<Baseline> {
        if staged.failed || source_epoch == 0 || staged.points.len() != self.points.len() {
            return Err(config_error("GI point baseline source or count is invalid"));
        }
        for (target, fields) in self.points.iter().zip(&staged.points) {
            if fields.value.is_none()
                || fields.received_time.is_none()
                || (target.quality_required && fields.quality.is_none())
                || (target.time_required && fields.time.is_none())
            {
                return Err(config_error("GI point baseline is incomplete"));
            }
        }
        let count = self.points.len();
        let route_bytes = Layout::array::<(i32, DataPointType, usize)>(count)
            .map_err(|_| report_capacity())?
            .size();
        let mut output = Baseline {
            data: Vec::new(),
            staged,
        };
        output.staged.admit_extra(route_bytes)?;
        let mut routes = Vec::new();
        routes
            .try_reserve_exact(count)
            .map_err(|_| report_capacity())?;
        if routes.capacity() != count {
            return Err(error("GI route capacity contract changed"));
        }
        for (slot, target) in self.points.iter().enumerate() {
            let point = &catalog.points[target.point_index];
            routes.push((point.device_id, point.kind, slot));
        }
        routes.sort_unstable_by_key(|(device, kind, slot)| (*device, *kind as u8, *slot));
        let mut group_count = 0usize;
        let mut names = 0usize;
        let mut previous = None;
        for &(device, kind, _) in &routes {
            if previous != Some((device, kind)) {
                group_count = group_count.checked_add(1).ok_or_else(report_capacity)?;
                let name = &catalog
                    .devices
                    .get(&device)
                    .ok_or_else(|| config_error("GI device is absent"))?
                    .name;
                names = names.checked_add(name.len()).ok_or_else(report_capacity)?;
                previous = Some((device, kind));
            }
        }
        let bytes = Layout::array::<NorthwardData>(group_count)
            .map_err(|_| report_capacity())?
            .size()
            .checked_add(
                Layout::array::<PointSample>(count)
                    .map_err(|_| report_capacity())?
                    .size(),
            )
            .and_then(|bytes| bytes.checked_add(names))
            .ok_or_else(report_capacity)?;
        output.staged.admit_extra(bytes)?;
        output
            .data
            .try_reserve_exact(group_count)
            .map_err(|_| report_capacity())?;
        if output.data.capacity() != group_count {
            return Err(error("GI envelope capacity contract changed"));
        }
        let timestamp = Utc::now();
        let mut start = 0usize;
        while start < routes.len() {
            let (device, kind, _) = routes[start];
            let length = routes[start..]
                .iter()
                .take_while(|(next_device, next_kind, _)| {
                    *next_device == device && *next_kind == kind
                })
                .count();
            let mut samples = Vec::new();
            samples
                .try_reserve_exact(length)
                .map_err(|_| report_capacity())?;
            if samples.capacity() != length {
                return Err(error("GI sample capacity contract changed"));
            }
            for &(_, _, slot) in &routes[start..start + length] {
                let target = &self.points[slot];
                let point = &catalog.points[target.point_index];
                let fields = mem::take(&mut output.staged.points[slot]);
                let value = fields
                    .value
                    .ok_or_else(|| error("GI admitted value disappeared"))?;
                let received = fields
                    .received_time
                    .ok_or_else(|| error("GI admitted receipt disappeared"))?;
                let mut sample =
                    PointSample::observed(point.id, Arc::clone(&point.key), value, received);
                sample.origin = mapping::origin(point, generation, Some(source_epoch));
                sample.source_quality = fields.quality.unwrap_or_default();
                sample.source_time_status = SourceTimeStatus::NotBound;
                if let Some(source) = fields.time {
                    sample.source_time = Some(source.time);
                    sample.source_time_status = SourceTimeStatus::Provided;
                    sample.time_quality = source.quality;
                }
                sample.protocol_time = fields.protocol_time.map(|time| ProtocolTimestamp {
                    kind: ProtocolTimeKind::ReportCreated,
                    time,
                });
                samples.push(sample);
            }
            let name = catalog
                .devices
                .get(&device)
                .ok_or_else(|| config_error("GI device disappeared"))?
                .name
                .clone();
            output.data.push(match kind {
                DataPointType::Telemetry => NorthwardData::Telemetry(TelemetryData::new_with_ts(
                    device, name, timestamp, samples,
                )),
                DataPointType::Attribute => NorthwardData::Attributes(
                    AttributeData::new_client_attributes_with_ts(device, name, timestamp, samples),
                ),
            });
            start += length;
        }
        drop(routes);
        output.staged.retained_bytes -= route_bytes;
        output
            .staged
            .lease
            .shrink_to(output.staged.lease.bytes() - route_bytes);
        Ok(output)
    }
}
