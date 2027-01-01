//! Install an additive read projection without creating a second production session.

use super::{
    factory_error, invalid, AtomicInstallError, ChannelActivationInput, ChannelStateStore,
    ComponentBackend, DeviceActivationInput, FactoryError, NGSouthwardManager, NativeDevice,
    NativePoint, RuntimeChannelView, RuntimeDelta, SouthwardDeviceObjects, SouthwardRegistration,
    SouthwardTopology, ValidatedChannelConfiguration, ValidatedDeviceConfiguration,
};
use crate::{
    commissioning::verification::capture::Registration,
    southward::{index::RuntimeIndex, ChannelInstance},
};
use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_runtime::allocation::Buffer;
use ng_gateway_sdk::{
    ingress::IngressGeneration,
    southward::{commissioning::Features, types::AccessMode, RuntimeDevice, RuntimePoint},
};
use std::sync::Arc;

impl NGSouthwardManager {
    /// Both construction and an in-session update use the original same-image objects.
    pub(super) fn native_topology(
        &self,
        channel: &RuntimeChannelView,
        bindings: &[ValidatedDeviceConfiguration],
    ) -> NGResult<SouthwardTopology> {
        let original = &self.allocation_budget;
        let mut devices = Buffer::try_with_capacity(original, bindings.len())?;
        for device in bindings {
            let converted = device
                .device
                .downcast_ref::<NativeDevice>()
                .ok_or_else(|| {
                    invalid("driver device belongs to another runtime representation")
                })?;
            let mut points = Buffer::try_with_capacity(original, device.points.len())?;
            for point in &device.points {
                let point = point.downcast_ref::<NativePoint>().ok_or_else(|| {
                    invalid("driver point belongs to another runtime representation")
                })?;
                points.try_push_with(|| point.model.raw.clone())?;
            }
            devices.try_push_with(|| SouthwardDeviceObjects {
                device: converted.model.raw.clone(),
                points,
            })?;
        }
        Ok(SouthwardTopology {
            channel: channel.raw()?.clone(),
            devices,
        })
    }
}

impl SouthwardRegistration {
    /// Only an installed driver that actually offers a local read projection may retain its link.
    pub(crate) fn can_extend_reads(&self) -> NGResult<bool> {
        match self.factory.backend() {
            ComponentBackend::Native(registered) => Ok(registered
                .factory
                .commissioning_features()
                .map_err(factory_error)?
                .contains(Features::EXTEND_READS)),
            ComponentBackend::Fixture(_) => Ok(false),
        }
    }
}

impl NGSouthwardManager {
    /// Validate that no installed point, command or device is being removed or replaced.
    /// The driver validates the native bindings again before entering the publication callback.
    pub(crate) fn extend_reads(
        &self,
        candidate: ValidatedChannelConfiguration,
        previous: u64,
        revision: u64,
        expected: IngressGeneration,
        registration: Option<Registration>,
    ) -> NGResult<()> {
        let id = candidate.channel_id();
        let existing = self
            .runtime
            .index
            .channels
            .get(&id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| invalid("the active association no longer exists"))?;
        if existing.configuration_revision != previous
            || previous.checked_add(1) != Some(revision)
            || !Arc::ptr_eq(&existing.registration, &candidate.registration)
            || !existing.registration.can_extend_reads()?
            || existing.config.name() != candidate.channel.name()
            || existing.config.report_type() != candidate.channel.report_type()
            || existing.config.connection_policy() != candidate.channel.connection_policy()
            || existing.config.period() != candidate.channel.period()
            || existing.config.status() != candidate.channel.status()
            || existing.config.collectable()
            || candidate.channel.collectable()
            || !existing.is_enabled()
            || candidate.devices.len() != self.runtime.index.channel_device_ids(id).len()
        {
            return Err(invalid(
                "the active association cannot accept this projection",
            ));
        }
        let ComponentBackend::Native(native) = existing.driver.backend() else {
            return Err(invalid(
                "the read projection requires its issuing native instance",
            ));
        };

        // The protocol must inspect the proposed native bindings even for existing IDs.
        // Retain these handles until the synchronous driver callback returns. Only the
        // host views may be replaced by their installed equivalents before that check.
        let topology = self.native_topology(&candidate.channel, &candidate.devices)?;
        let devices = candidate
            .devices
            .into_iter()
            .map(|device| DeviceReads::prepare(&self.runtime.index, id, device))
            .collect::<NGResult<Vec<_>>>()?;
        let publication = ReadPublication {
            manager: self,
            existing: &existing,
            revision,
            devices,
            registration,
        };
        let mut deltas = Vec::with_capacity(publication.devices.len());
        let mut rejected = None;
        let result =
            native
                .object
                .extend_southward_reads(native.generation(), expected, &topology, || {
                    existing
                        .ingress
                        .publish_read_extension(expected, |prior| {
                            publication.install(prior, &mut deltas)
                        })
                        .map_err(|error| {
                            rejected = Some(error);
                            FactoryError::InvalidOutput
                        })
                });
        if let Some(error) = rejected {
            return Err(error);
        }
        // Even a native status failure after a successful callback must not
        // suppress the topology invalidation for already published host slots.
        if !deltas.is_empty() {
            self.refresh_topology_metrics();
        }
        for delta in deltas {
            let _listeners = self.runtime.index.runtime_delta_tx.send(delta);
        }
        result.map_err(factory_error)
    }
}

/// A candidate includes the entire table. Existing slots and per-ID entries
/// must keep sharing the same model even after many single-point additions.
struct DeviceReads {
    device: Arc<dyn RuntimeDevice>,
    points: Vec<Arc<dyn RuntimePoint>>,
    added: Vec<Arc<dyn RuntimePoint>>,
}

impl DeviceReads {
    fn prepare(
        index: &RuntimeIndex,
        channel_id: i32,
        candidate: ValidatedDeviceConfiguration,
    ) -> NGResult<Self> {
        let device_id = candidate.device.id();
        let device = index
            .devices
            .get(&device_id)
            .map(|current| Arc::clone(&current.config))
            .ok_or_else(|| invalid("the installed device no longer exists"))?;
        if device.channel_id() != channel_id
            || device.device_name() != candidate.device.device_name()
            || device.device_type() != candidate.device.device_type()
            || device.status() != candidate.device.status()
        {
            return Err(invalid("the installed device binding changed"));
        }

        let previous = index.get_device_points(device_id).len();
        let mut points = candidate.points;
        let additional = points
            .len()
            .checked_sub(previous)
            .ok_or_else(|| invalid("the projection removes existing points"))?;
        let mut added = Vec::new();
        added
            .try_reserve_exact(additional)
            .map_err(|_| NGError::DataAdmission)?;
        for point in &mut points {
            if let Some(current) = index.point_entries_by_id.get(&point.id()) {
                let meta = &current.meta;
                if meta.device_id != device_id
                    || meta.channel_id != channel_id
                    || meta.point_key.as_ref() != point.key()
                    || meta.point_name.as_ref() != point.name()
                {
                    return Err(invalid("an installed point changed identity"));
                }
                if meta.point_type != point.r#type()
                    || meta.access_mode != point.access_mode()
                    || meta.data_type != point.data_type()
                    || current.point.wire_data_type() != point.wire_data_type()
                    || current.point.logical_data_type() != point.logical_data_type()
                    || current.point.snapshot_scope() != point.snapshot_scope()
                {
                    return Err(invalid("an existing read or control declaration changed"));
                }
                if meta.unit.as_deref() != point.unit()
                    || meta.min_value != point.min_value()
                    || meta.max_value != point.max_value()
                    || meta.transform != *point.transform()
                {
                    return Err(invalid(
                        "an installed point changed its conversion or limits",
                    ));
                }
                *point = Arc::clone(&current.point);
            } else {
                if point.access_mode() != AccessMode::Read {
                    return Err(invalid("a read extension cannot install a writable target"));
                }
                if added.len() == additional {
                    return Err(invalid("the projection replaces existing points"));
                }
                added.push(Arc::clone(point));
            }
        }
        if added.len() != additional {
            return Err(invalid(
                "the projection does not preserve the installed points",
            ));
        }
        Ok(Self {
            device,
            points,
            added,
        })
    }
}

struct ReadPublication<'a> {
    manager: &'a NGSouthwardManager,
    existing: &'a ChannelInstance,
    revision: u64,
    devices: Vec<DeviceReads>,
    registration: Option<Registration>,
}

impl ReadPublication<'_> {
    /// The driver holds its mapping fence and the ingress owns its session lock.
    /// Publish all indexes before the same connection starts using the new map.
    fn install(
        self,
        prior: &Arc<ChannelStateStore>,
        deltas: &mut Vec<RuntimeDelta>,
    ) -> NGResult<Arc<ChannelStateStore>> {
        let config = &self.existing.config;
        let runtime = &self.manager.runtime;
        let mut current = runtime
            .index
            .channels
            .get_mut(&config.id())
            .ok_or(NGError::ServiceUnavailable)?;
        if current.configuration_revision != self.existing.configuration_revision
            || !current.driver.same_instance(&self.existing.driver)
            || !current.state.phase.is_connected()
            || !Arc::ptr_eq(&self.existing.ingress, &current.ingress)
        {
            return Err(invalid("the live activation owner changed"));
        }
        let input = ChannelActivationInput {
            channel_id: config.id(),
            channel_name: config.name(),
            report_type: config.report_type(),
            devices: self
                .devices
                .iter()
                .map(|item| DeviceActivationInput {
                    device: item.device.as_ref(),
                    points: &item.points,
                })
                .collect(),
        };
        let next = runtime.slot_directory.extend_reads(input, prior, |slots| {
            let store = prior.extended(slots).map_err(|error| AtomicInstallError::Runtime(error.into()))?;
            let store = Arc::new(store);
            if let Some(registration) = self.registration {
                if let Err(cause) = registration.install(&store) {
                    tracing::warn!(%cause, "Read extension has no admissible verification window");
                }
            }
            Ok::<_, AtomicInstallError>(store)
        }).map_err(AtomicInstallError::into_ng_error)?;
        for DeviceReads {
            device,
            points,
            added,
        } in self.devices
        {
            if added.is_empty() {
                continue;
            }
            for point in &added {
                runtime
                    .index
                    .upsert_point_entry(config.name(), &device, point, None);
            }
            runtime.index.set_device_points(device.id(), points);
            deltas.push(RuntimeDelta::PointsChanged {
                device,
                added,
                updated: Vec::new(),
                removed: Vec::new(),
            });
        }
        current.configuration_revision = self.revision;
        Ok(next)
    }
}
