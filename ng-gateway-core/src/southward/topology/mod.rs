//! Strict configuration validation and fenced channel-generation activation.
//!
//! Validation is synchronous and performs no driver initialization. A gateway
//! coordinator commits desired state, revokes and stops every affected channel,
//! prepares drivers, installs the complete batch, then awaits real readiness.

mod extension;

use super::{
    bus::SouthwardDataBus,
    index::DeviceActions,
    ingress::{capacity::ChannelRetainedBudget, ChannelSampleIngress},
    loader::SouthwardRegistration,
    material_quota::{MaterialQuotaOwner, MaterialWork},
    native_driver::{NativeDriver, ObservedDriver, RuntimeDriver},
    native_material::PreparedChannelMaterial,
    native_models::{
        self, factory_error, NativeAction, NativeDevice, NativePoint, RuntimeChannelView,
    },
    observer::{ChannelBoundTransportMeter, SouthwardChannelObserverFactory},
    state::{
        slots::{
            ChannelActivationInput, ChannelTopologySnapshot, DeviceActivationInput, SlotError,
        },
        snapshot::PreparedEmptyVersion,
        ChannelStateStore,
    },
    ChannelInstance, DeviceInstance, NGSouthwardManager,
};
use crate::{
    capability::InstalledDefinitions,
    collection::plan::ChannelCollectionPlanner,
    lifecycle::StartPolicy,
    native_operation::{ComponentBackend, OperationScope},
};
use ng_gateway_models::value::{range::TypedRange, NGValue};
use tokio::{
    sync::watch,
    time::{self, Instant as TimeInstant},
};
use tokio_util::sync::CancellationToken;

use chrono::Utc;
use dashmap::{mapref::entry::Entry, DashMap};
use ng_gateway_common::metrics::southward::devices::PreparedDeviceMetrics;
use ng_gateway_domain::{
    domain::control::feedback::Requirement,
    error::{engineering::EngineeringError, material::MaterialError, NGError, NGResult},
    ports::topology::{ChannelInput, ChannelTopologyInput},
};
use ng_gateway_native::{
    budget::HostBudgetProvider,
    ethernet_capture::EthernetCaptureProvider,
    factory::{DriverConfiguration, FactoryError},
    observer::ObserverProvider,
    revocation::RevocationProvider,
    sample_batch::SampleBatchProvider,
    sample_generation::SampleGenerationProvider,
    southward_instance::{SouthwardDeviceObjects, SouthwardServices, SouthwardTopology},
    transport_meter::TransportMeterProvider,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    error::DriverError,
    ffi::abi,
    ingress::{IngressError, SampleIngress},
    installation::InstallationRoot,
    southward::{
        model::SouthwardInitContext,
        preparation::{Context, Prepared},
        types::{DeviceState, Status},
        RuntimeAction, RuntimeDelta, RuntimeDevice, RuntimePoint,
    },
    supervision::{
        observer::{ObserverFactory, SouthwardObserverLabels},
        state::{ConnectionState, Phase},
    },
};
use std::{
    collections::HashSet,
    env,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    iter, str as std_str,
    sync::Arc,
    time::{Duration, Instant},
};

/// Runtime ownership survives the activation coordinator's cancellation.
pub(crate) enum ChannelCandidateState {
    /// Factory creation has not returned an owned driver yet.
    Preparing,
    /// A created driver remains owned until installed or its shutdown is confirmed.
    Owned {
        instance: Box<ChannelInstance>,
        quarantined: bool,
    },
}

/// Exactly one reservation exists per configured channel and activation attempt.
/// Dropping a prepared batch fences its candidate without losing driver ownership.
struct CandidateReservation {
    channel_id: i32,
    registry: Arc<DashMap<i32, ChannelCandidateState>>,
    released: bool,
}

impl CandidateReservation {
    fn acquire(
        channel_id: i32,
        registry: &Arc<DashMap<i32, ChannelCandidateState>>,
    ) -> NGResult<Self> {
        match registry.entry(channel_id) {
            Entry::Occupied(_) => Err(NGError::ShutdownError(format!(
                "Channel {channel_id} still owns a prepared or quarantined candidate"
            ))),
            Entry::Vacant(entry) => {
                entry.insert(ChannelCandidateState::Preparing);
                Ok(Self {
                    channel_id,
                    registry: Arc::clone(registry),
                    released: false,
                })
            }
        }
    }

    fn retain(&self, instance: &ChannelInstance) {
        self.registry.insert(
            self.channel_id,
            ChannelCandidateState::Owned {
                instance: Box::new(instance.clone()),
                quarantined: false,
            },
        );
    }

    fn release(&mut self) {
        self.registry.remove(&self.channel_id);
        self.released = true;
    }
}

impl Drop for CandidateReservation {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        match self.registry.entry(self.channel_id) {
            Entry::Occupied(mut entry) => match entry.get_mut() {
                ChannelCandidateState::Preparing => {
                    entry.remove();
                }
                ChannelCandidateState::Owned { quarantined, .. } => *quarantined = true,
            },
            Entry::Vacant(_) => {}
        }
    }
}

struct ValidatedDeviceConfiguration {
    device: Arc<dyn RuntimeDevice>,
    points: Vec<Arc<dyn RuntimePoint>>,
    actions: DeviceActions,
}

/// Purely converted configuration. No driver has been created or connected.
pub(crate) struct ValidatedChannelConfiguration {
    registration: Arc<SouthwardRegistration>,
    scope: OperationScope,
    prepared: Option<PreparedChannelMaterial>,
    channel: Arc<RuntimeChannelView>,
    devices: Vec<ValidatedDeviceConfiguration>,
    indexes: DataLease,
}

impl ValidatedChannelConfiguration {
    /// Reject unsatisfiable conditions before publishing the new topology.
    pub(crate) fn verify_feedback(&self, requirements: &[Requirement]) -> NGResult<()> {
        if requirements.is_empty() {
            return Ok(());
        }
        let mut matched = 0;
        for device in &self.devices {
            for point in &device.points {
                let Ok(index) =
                    requirements.binary_search_by_key(&point.id(), |item| i32::from(item.point_id))
                else {
                    continue;
                };
                if device.device.status() != Status::Enabled
                    || !point.readable()
                    || point.feedback_basis() != Some(requirements[index].basis)
                {
                    return Err(invalid(
                        "feedback source cannot provide the selected quality proof",
                    ));
                }
                matched += 1;
            }
        }
        if matched != requirements.len() {
            return Err(invalid("feedback source missing after native conversion"));
        }
        Ok(())
    }

    /// Attach only resources whose immutable policy exactly matches the converted topology.
    pub(crate) fn attach_materials(
        &mut self,
        value: Option<PreparedChannelMaterial>,
    ) -> NGResult<()> {
        let valid = match self.registration.factory.backend() {
            ComponentBackend::Native(registration) => {
                let material = match &value {
                    Some(PreparedChannelMaterial::Native(value)) => Some(&**value),
                    None => None,
                    Some(PreparedChannelMaterial::Linked(_)) => {
                        return Err(invalid(
                            "compiled channel resources belong to another factory",
                        ));
                    }
                };
                let required = registration
                    .factory
                    .southward_preparation_bytes(self.channel.raw()?, material)
                    .map_err(factory_error)?;
                match material {
                    Some(material) if required > 0 => {
                        let retained = material.retained_material_bytes().map_err(factory_error)?;
                        retained > 0 && retained <= required
                    }
                    None => required == 0,
                    _ => false,
                }
            }
            ComponentBackend::Fixture(factory) => {
                let channel = self.channel.linked()?;
                let required = factory
                    .preparation_bytes(channel.as_ref())
                    .map_err(driver_error)?;
                match &value {
                    Some(PreparedChannelMaterial::Linked(value)) => {
                        required > 0 && value.resources().accepts(channel.as_ref())
                    }
                    None => required == 0,
                    _ => false,
                }
            }
        };
        if !valid {
            return Err(invalid(
                "compiled resources do not match committed channel material policy",
            ));
        }
        self.prepared = value;
        Ok(())
    }
    /// Channel whose desired configuration this value represents.
    pub(crate) fn channel_id(&self) -> i32 {
        self.channel.id()
    }
}

/// A new inactive binding, ready for installation after old sources stop.
pub(crate) struct PreparedChannelActivation {
    instance: ChannelInstance,
    device_metrics: PreparedDeviceMetrics,
    empty_state: Option<PreparedEmptyVersion>,
    devices: Vec<ValidatedDeviceConfiguration>,
    reservation: CandidateReservation,
    _indexes: DataLease,
}

/// Internal rollback error unifying slot allocation and state-store construction failures.
enum AtomicInstallError {
    Slot(SlotError),
    Runtime(NGError),
}

impl From<SlotError> for AtomicInstallError {
    fn from(error: SlotError) -> Self {
        Self::Slot(error)
    }
}

impl AtomicInstallError {
    fn into_ng_error(self) -> NGError {
        match self {
            Self::Slot(error) => NGError::InvalidStateError(error.to_string()),
            Self::Runtime(error) => error,
        }
    }
}

impl PreparedChannelActivation {
    /// Channel that will be replaced by this prepared generation.
    pub(crate) fn channel_id(&self) -> i32 {
        self.instance.config.id()
    }
}

/// A batch whose stopped-source and identity checks have all succeeded.
pub(crate) struct ValidatedChannelInstallation {
    channels: Vec<PreparedChannelActivation>,
}

/// Failed preflight retains ownership so the coordinator can stop candidates.
pub(crate) struct ChannelInstallRejection {
    pub error: NGError,
    pub prepared: Vec<PreparedChannelActivation>,
}

/// Successful activation states; failures remain structured errors to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChannelActivationState {
    /// Configuration is installed, but the channel is intentionally disabled.
    Disabled,
    /// The new supervisor actually reached Connected after initialization.
    Ready,
}

impl NGSouthwardManager {
    /// Validate the topology staged by an installed configuration writer.
    pub(crate) fn validate_staged_topology(
        &self,
        topology: ChannelTopologyInput,
    ) -> NGResult<ValidatedChannelConfiguration> {
        let ChannelTopologyInput {
            channel:
                ChannelInput {
                    channel_id,
                    driver_id,
                    status,
                    model,
                },
            devices: configured_devices,
        } = topology;
        let registration = self
            .southward_registry
            .get(&driver_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| NGError::DriverError(format!("Unknown driver id: {}", driver_id)))?;
        let factory = &registration.factory;
        let original = &self.model_budget;
        let scope = OperationScope::new()?;
        let source = model?;
        let runtime_channel = match factory.backend() {
            ComponentBackend::Native(registration) => {
                let (raw, properties) = native_models::convert(
                    &registration.factory,
                    original,
                    DriverConfiguration::Channel(&source),
                )?;
                RuntimeChannelView::native(original, raw, properties)?
            }
            ComponentBackend::Fixture(factory) => RuntimeChannelView::from_linked(
                factory
                    .convert_runtime_channel(source)
                    .map_err(driver_error)?,
            ),
        };
        if runtime_channel.id() != channel_id
            || runtime_channel.driver_id() != driver_id
            || runtime_channel.status() != status
        {
            return Err(invalid(
                "channel converter changed its identity or enabled status",
            ));
        }
        let mut device_ids = HashSet::new();
        let mut point_ids = HashSet::new();
        let mut action_ids = HashSet::new();
        let mut device_names = HashSet::new();
        // These vectors outlive the SQL projection and travel through the
        // handoff or quarantine. Every native object owns its own backing.
        let indexes = DataLease::from(ByteLease::new(original.clone()));
        let mut devices = Buffer::try_with_capacity(original, configured_devices.len())?;
        for (device, points, actions) in configured_devices {
            if device.channel_id != channel_id || !device_ids.insert(device.id) {
                return Err(invalid(
                    "device belongs to another channel or is duplicated",
                ));
            }
            let device_id = device.id;
            let device_status = device.status;
            let model = device;
            let runtime_device: Arc<dyn RuntimeDevice> = match factory.backend() {
                ComponentBackend::Native(registration) => {
                    let (raw, properties) = native_models::convert(
                        &registration.factory,
                        original,
                        DriverConfiguration::Device(&model),
                    )?;
                    NativeDevice::new(original, raw, properties)?
                }
                ComponentBackend::Fixture(factory) => factory
                    .convert_runtime_device(model)
                    .map_err(driver_error)?,
            };
            if runtime_device.id() != device_id
                || runtime_device.channel_id() != channel_id
                || runtime_device.status() != device_status
            {
                return Err(invalid("device converter changed its binding"));
            }
            if !device_names.insert(runtime_device.device_name().to_string()) {
                return Err(invalid("duplicate device name"));
            }
            let mut point_keys = HashSet::new();
            let mut runtime_points = Buffer::try_with_capacity(original, points.len())?;
            for point in points {
                if point.device_id != device_id || !point_ids.insert(point.id) {
                    return Err(invalid("point belongs to another device or is duplicated"));
                }
                let point_id = point.id;
                let data_type = point.data_type;
                let access_mode = point.access_mode;
                let model = point;
                let runtime_point: Arc<dyn RuntimePoint> = match factory.backend() {
                    ComponentBackend::Native(registration) => {
                        let (raw, properties) = native_models::convert(
                            &registration.factory,
                            original,
                            DriverConfiguration::Point(&model),
                        )?;
                        NativePoint::new(original, raw, properties)?
                    }
                    ComponentBackend::Fixture(factory) => {
                        factory.convert_runtime_point(model).map_err(driver_error)?
                    }
                };
                if runtime_point.id() != point_id || runtime_point.device_id() != device_id {
                    return Err(invalid("point converter changed its binding"));
                }
                if runtime_point.data_type() != data_type
                    || runtime_point.access_mode() != access_mode
                {
                    return Err(invalid(
                        "point converter changed its declared type or access mode",
                    ));
                }
                TypedRange::new(
                    runtime_point.logical_data_type(),
                    runtime_point.min_value(),
                    runtime_point.max_value(),
                )
                .map_err(|cause| invalid(&format!("invalid logical point range: {cause}")))?;
                if !point_keys.insert(runtime_point.key().to_string()) {
                    return Err(invalid("duplicate point key in device"));
                }
                runtime_points.try_push_with(|| runtime_point)?;
            }
            let mut runtime_actions = Buffer::try_with_capacity(original, actions.len())?;
            for action in actions {
                if action.device_id != device_id || !action_ids.insert(action.id) {
                    return Err(invalid("action belongs to another device or is duplicated"));
                }
                if action.command == "ng.point.write" || action.command.trim().is_empty() {
                    return Err(invalid("missing or reserved action command"));
                }
                let action_id = action.id;
                let model = action;
                let target = model.target.clone();
                let runtime_action: Arc<dyn RuntimeAction> = match factory.backend() {
                    ComponentBackend::Native(registration) => {
                        let (raw, properties) = native_models::convert(
                            &registration.factory,
                            original,
                            DriverConfiguration::Action(&model),
                        )?;
                        NativeAction::new(original, raw, properties)?
                    }
                    ComponentBackend::Fixture(factory) => factory
                        .convert_runtime_action(model)
                        .map_err(driver_error)?,
                };
                if runtime_action.id() != action_id
                    || runtime_action.device_id() != device_id
                    || runtime_action.target() != &target
                {
                    return Err(invalid("action converter changed its binding"));
                }
                for parameter in runtime_action.input_parameters() {
                    let logical = parameter.logical_data_type();
                    let range =
                        TypedRange::new(logical, parameter.min_value(), parameter.max_value())
                            .map_err(|cause| {
                                invalid(&format!("invalid action parameter range: {cause}"))
                            })?;
                    if let Some(raw) = parameter.default_value() {
                        let value =
                            NGValue::try_from_json_scalar(logical, raw).ok_or_else(|| {
                                invalid("action default does not match its declared logical type")
                            })?;
                        range
                            .check(&value)
                            .map_err(|_| invalid("action default outside configured range"))?;
                    }
                }
                runtime_actions.try_push_with(|| runtime_action)?;
            }
            let points = runtime_points.transfer(&indexes)?;
            let actions = DeviceActions::new(runtime_actions.transfer(&indexes)?, original)?;
            devices.try_push_with(|| ValidatedDeviceConfiguration {
                device: runtime_device,
                points,
                actions,
            })?;
        }
        if let ComponentBackend::Native(installed) = factory.backend() {
            let total = devices
                .iter()
                .try_fold(1_usize, |size, device| {
                    size.checked_add(1)?
                        .checked_add(device.points.len())?
                        .checked_add(device.actions.entries.len())
                })
                .ok_or(NGError::DataAdmission)?;
            let models = devices.iter().flat_map(|item| {
                let device = iter::once_with(|| {
                    item.device
                        .downcast_ref::<NativeDevice>()
                        .map(|value| &*value.model.raw)
                        .ok_or(FactoryError::InvalidOutput)
                });
                let points = item.points.iter().map(|point| {
                    point
                        .downcast_ref::<NativePoint>()
                        .map(|value| &*value.model.raw)
                        .ok_or(FactoryError::InvalidOutput)
                });
                let actions = item.actions.entries.iter().map(|action| {
                    action
                        .downcast_ref::<NativeAction>()
                        .map(|value| &*value.model.raw)
                        .ok_or(FactoryError::InvalidOutput)
                });
                device.chain(points).chain(actions)
            });
            let channel = iter::once(Ok(&**runtime_channel.raw()?));
            installed
                .factory
                .validate_driver_models(total, channel.chain(models))
                .map_err(|error| match error {
                    FactoryError::Status(abi::NG_STATUS_CONFIGURATION) => {
                        invalid("the driver rejected inconsistent device, point or action bindings")
                    }
                    other => factory_error(other),
                })?;
        }
        Ok(ValidatedChannelConfiguration {
            registration,
            scope,
            prepared: None,
            channel: runtime_channel,
            devices: devices.transfer(&indexes)?,
            indexes,
        })
    }

    /// Compile exact resources before any configuration SQL writer opens a transaction.
    pub(crate) async fn prepare_channel_materials(
        &self,
        channel: ChannelInput,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> NGResult<Option<PreparedChannelMaterial>> {
        let validated = self
            .validate_staged_topology(ChannelTopologyInput {
                channel,
                devices: Vec::new(),
            })
            .map_err(topology_validation_error)?;
        match validated.registration.factory.backend() {
            ComponentBackend::Native(registration) => {
                self.prepare_native_material(
                    registration,
                    &validated.scope,
                    &validated.channel,
                    deadline,
                    cancel,
                )
                .await
            }
            ComponentBackend::Fixture(factory) => {
                let channel = Arc::clone(validated.channel.linked()?);
                let bytes = factory
                    .preparation_bytes(channel.as_ref())
                    .map_err(material_error)?;
                if bytes == 0 {
                    return Ok(None);
                }
                let _compiling = MaterialQuotaOwner::reserve_work(
                    &self.runtime.material_quota,
                    MaterialWork::Compile,
                )?;
                let mut reservation =
                    MaterialQuotaOwner::reserve_bytes(&self.runtime.material_quota, bytes)?;
                let context = Context {
                    installation_root: InstallationRoot::new(
                        &env::current_dir()?,
                        &HostBudgetProvider::retained_sdk(&self.allocation_budget)?,
                    )?,
                    originals: Arc::clone(&self.runtime.originals),
                    channel,
                    revocations: Arc::clone(&self.runtime.revocations),
                    deadline,
                    cancel,
                };
                context.check().map_err(material_error)?;
                let resource = factory
                    .prepare_configuration(context.clone())
                    .await
                    .map_err(material_error)?
                    .ok_or_else(|| {
                        invalid(
                            "material compiler returned no resources for a positive reservation",
                        )
                    })?;
                context.check().map_err(material_error)?;
                if !resource.accepts(context.channel.as_ref()) {
                    return Err(invalid("material compiler changed its channel policy"));
                }
                let retained_bytes = resource.retained_bytes();
                if retained_bytes == 0 || retained_bytes > bytes {
                    return Err(invalid(
                        "material compiler exceeded its reserved resource envelope",
                    ));
                }
                let retained = reservation
                    .split(retained_bytes)
                    .ok_or_else(|| invalid("material byte reservation cannot be retained"))?;
                drop(reservation);
                Ok(Some(PreparedChannelMaterial::Linked(Prepared::new(
                    resource,
                    Arc::new(retained),
                ))))
            }
        }
    }

    /// Retain compiled state while checking exact originals immediately before SQL.
    pub(crate) async fn verify_channel_materials(
        &self,
        channel: ChannelInput,
        value: &PreparedChannelMaterial,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> NGResult<()> {
        let validated = self
            .validate_staged_topology(ChannelTopologyInput {
                channel,
                devices: Vec::new(),
            })
            .map_err(topology_validation_error)?;
        match (validated.registration.factory.backend(), value) {
            (ComponentBackend::Native(registration), PreparedChannelMaterial::Native(material)) => {
                self.verify_native_material(
                    registration,
                    &validated.scope,
                    &validated.channel,
                    material.clone(),
                    deadline,
                    cancel,
                )
                .await
            }
            (ComponentBackend::Fixture(factory), PreparedChannelMaterial::Linked(material)) => {
                let channel = Arc::clone(validated.channel.linked()?);
                if !material.resources().accepts(channel.as_ref()) {
                    return Err(invalid(
                        "compiled resources do not match reviewed material policy",
                    ));
                }
                let _checking = MaterialQuotaOwner::reserve_work(
                    &self.runtime.material_quota,
                    MaterialWork::Verify,
                )?;
                factory
                    .verify_configuration(
                        Arc::clone(material.resources()),
                        Context {
                            installation_root: InstallationRoot::new(
                                &env::current_dir()?,
                                &HostBudgetProvider::retained_sdk(&self.allocation_budget)?,
                            )?,
                            originals: Arc::clone(&self.runtime.originals),
                            channel,
                            revocations: Arc::clone(&self.runtime.revocations),
                            deadline,
                            cancel,
                        },
                    )
                    .await
                    .map_err(material_error)
            }
            _ => Err(invalid(
                "compiled channel resources belong to another factory",
            )),
        }
    }

    /// Construct a driver only after the caller committed desired state and
    /// revoked the old source. Do not call this across a database transaction.
    pub(crate) async fn prepare_channel_activation(
        &self,
        validated: ValidatedChannelConfiguration,
        desired_revision: u64,
        bus: &Arc<SouthwardDataBus>,
    ) -> NGResult<PreparedChannelActivation> {
        if desired_revision == 0 {
            return Err(invalid("desired configuration revision must be positive"));
        }
        let channel_id = validated.channel_id();
        let previous_ingress = self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .map(|channel| Arc::clone(&channel.ingress));
        if let Some(existing) = previous_ingress {
            if !existing.is_revoked().map_err(ingress_error)? {
                return Err(invalid(
                    "old channel ingress must be revoked before driver preparation",
                ));
            }
        }
        let reservation = CandidateReservation::acquire(channel_id, &self.runtime.candidates)?;
        let driver_label: Arc<str> = Arc::from(validated.channel.driver_id().to_string());
        let prom = self
            .metrics_hub
            .register_southward_channel_metrics(channel_id, Arc::clone(&driver_label))?;
        let device_metrics = PreparedDeviceMetrics::new(
            validated.devices.iter().map(|device| device.device.id()),
            self.runtime.pending_ingress.host().clone(),
        )?;
        let points = validated
            .devices
            .iter()
            .try_fold(0usize, |count, device| {
                count.checked_add(device.points.len())
            })
            .ok_or_else(|| invalid("channel point count overflow"))?;
        let empty_state = PreparedEmptyVersion::try_new(&self.runtime.retained_memory, points)?;
        let ingress = ChannelSampleIngress::new(
            &self.runtime,
            Arc::clone(bus),
            Arc::clone(&prom),
            channel_id,
        )
        .map_err(ingress_error)?;
        let observers = SouthwardChannelObserverFactory::new(
            channel_id,
            Arc::clone(&prom),
            Arc::clone(&self.metrics_hub),
            Arc::clone(&ingress),
        );
        let installed: NGResult<(RuntimeDriver, InstalledDefinitions)> = async {
            match validated.registration.factory.backend() {
                ComponentBackend::Native(registration) => {
                    let original = &self.allocation_budget;
                    let pending = self.runtime.pending_ingress.clone();
                    let (state, connection) =
                        watch::channel(ConnectionState::arc_now(Phase::Disconnected, 0));
                    let observer = Arc::new(ObservedDriver {
                        observer: observers.create_southward(SouthwardObserverLabels {
                            channel_id,
                            driver_kind: Arc::from(
                                validated.registration.identity().driver_type.as_str(),
                            ),
                        }),
                        state,
                    });
                    let services = SouthwardServices {
                        pending_ingress: HostBudgetProvider::new(pending.host())?,
                        revocations: RevocationProvider::new(
                            original,
                            self.host_runtime.clone(),
                            Arc::clone(&self.runtime.revocations),
                        )?,
                        ethernet: EthernetCaptureProvider::new(
                            original,
                            Arc::clone(&self.runtime.ethernet_captures),
                        )?,
                        generations: SampleGenerationProvider::new(
                            original,
                            Arc::clone(&ingress) as _,
                        )?,
                        samples: SampleBatchProvider::new(
                            original,
                            pending,
                            Arc::clone(&ingress) as _,
                        )?,
                        transport: TransportMeterProvider::new(
                            original,
                            Arc::new(ChannelBoundTransportMeter::new(Arc::clone(&prom))),
                        )?,
                        observer: ObserverProvider::new(original, observer)?,
                    };
                    let services = Shared::try_new(original, || services)?;
                    let topology = self.native_topology(&validated.channel, &validated.devices)?;
                    let prepared = match validated.prepared {
                        Some(PreparedChannelMaterial::Native(material)) => Some(material),
                        None => None,
                        Some(PreparedChannelMaterial::Linked(_)) => {
                            return Err(invalid(
                                "driver material belongs to another runtime representation",
                            ))
                        }
                    };
                    let operation = registration
                        .factory
                        .create_southward_instance(
                            validated.scope.key()?,
                            topology,
                            services,
                            prepared,
                        )
                        .map_err(factory_error)?;
                    let outcome = operation.outcome().await;
                    if outcome.detail_admission_failed {
                        return Err(IoError::from(StdErrorKind::OutOfMemory).into());
                    }
                    if outcome.status != abi::NG_STATUS_OK {
                        if let Some(reason) = outcome
                            .detail
                            .as_deref()
                            .and_then(|bytes| std_str::from_utf8(bytes).ok())
                        {
                            return Err(NGError::DriverError(reason.into()));
                        }
                        return Err(factory_error(FactoryError::Status(outcome.status)));
                    }
                    let object = outcome
                        .object
                        .ok_or_else(|| invalid("native factory returned no installed channel"))?;
                    Ok((
                        NativeDriver::admit(original, object, validated.scope, connection)?,
                        InstalledDefinitions::Native(Arc::clone(&registration.capabilities)),
                    ))
                }
                ComponentBackend::Fixture(factory) => {
                    let prepared = match validated.prepared {
                        Some(PreparedChannelMaterial::Linked(material)) => Some(material),
                        None => None,
                        Some(PreparedChannelMaterial::Native(_)) => {
                            return Err(invalid(
                                "driver material belongs to another runtime representation",
                            ))
                        }
                    };
                    let ctx = {
                        let allocation_budget =
                            HostBudgetProvider::retained_sdk(&self.allocation_budget)?;
                        SouthwardInitContext {
                            installation_root: InstallationRoot::new(
                                &env::current_dir()?,
                                &allocation_budget,
                            )?,
                            allocation_budget,
                            model_budget: HostBudgetProvider::retained_sdk(&self.model_budget)?,
                            pending_ingress: self.runtime.pending_ingress.sdk().clone(),
                            prepared,
                            revocations: Arc::clone(&self.runtime.revocations),
                            ethernet_captures: Arc::clone(&self.runtime.ethernet_captures),
                            devices: validated
                                .devices
                                .iter()
                                .map(|device| Arc::clone(&device.device))
                                .collect(),
                            points_by_device: validated
                                .devices
                                .iter()
                                .map(|device| (device.device.id(), device.points.clone()))
                                .collect(),
                            runtime_channel: Arc::clone(validated.channel.linked()?),
                            ingress: Arc::clone(&ingress) as Arc<dyn SampleIngress>,
                            channel_id,
                            transport_meter: Arc::new(ChannelBoundTransportMeter::new(Arc::clone(
                                &prom,
                            ))),
                            observer_factory: Arc::new(observers),
                        }
                    };
                    let driver = factory.create_driver(ctx).await.map_err(driver_error)?;
                    Ok((
                        RuntimeDriver::fixture(driver),
                        InstalledDefinitions::Linked(factory.capabilities()),
                    ))
                }
            }
        }
        .await;
        let (driver, definitions) = match installed {
            Ok(installed) => installed,
            Err(error) => {
                self.unregister_candidate_metrics(channel_id, &driver_label);
                return Err(error);
            }
        };
        let now = Utc::now();
        let instance = ChannelInstance {
            confirmation: None,
            configuration_revision: desired_revision,
            ingress,
            collection_planner: Arc::new(ChannelCollectionPlanner::new()),
            driver,
            definitions,
            boot_certificate: None,
            registration: validated.registration,
            status: validated.channel.status(),
            config: validated.channel,
            state: ConnectionState::arc_now(Phase::Disconnected, 0),
            prom,
            driver_label,
            created_at: now,
            last_activity: now,
        };
        reservation.retain(&instance);
        Ok(PreparedChannelActivation {
            instance,
            device_metrics,
            empty_state: Some(empty_state),
            devices: validated.devices,
            reservation,
            _indexes: validated.indexes,
        })
    }

    /// Permanently close source admission and the host write gate before any
    /// new configuration becomes visible. The coordinator then stops I/O.
    pub(crate) fn revoke_channel_ingress(&self, channel_id: i32) -> NGResult<()> {
        let ingress = self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .map(|entry| Arc::clone(&entry.ingress));
        if let Some(ingress) = ingress {
            if ingress.revoke(&self.metrics_hub).map_err(ingress_error)? {
                self.metrics_hub.dec_southward_connected_channels();
            }
        }
        Ok(())
    }

    /// Stop a revoked source and propagate its real shutdown result to the
    /// activation coordinator. An ignored stop error must not permit install.
    pub(crate) async fn stop_revoked_channel(&self, channel_id: i32) -> NGResult<()> {
        let Some((driver, ingress)) = self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .map(|channel| (channel.driver.clone(), Arc::clone(&channel.ingress)))
        else {
            return Ok(());
        };
        if !ingress.is_revoked().map_err(ingress_error)? {
            return Err(invalid(
                "channel ingress must be revoked before activation shutdown",
            ));
        }
        driver.stop().await.map_err(driver_error)?;
        let state = driver.subscribe_connection_state();
        if !matches!(state.borrow().phase, Phase::Disconnected | Phase::Failed) {
            return Err(invalid("previous driver did not finish stopping"));
        }
        ingress.confirm_shutdown().map_err(ingress_error)?;
        Ok(())
    }

    /// Publish a terminal runtime state for a failed desired revision once the
    /// matching installed generation, or the older replaced one, is fenced.
    pub(crate) fn record_activation_failure(
        &self,
        channel_id: i32,
        desired_revision: u64,
        reason: &str,
    ) -> NGResult<()> {
        let ingress = self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .filter(|channel| channel.configuration_revision <= desired_revision)
            .map(|channel| Arc::clone(&channel.ingress));
        if let Some(ingress) = ingress {
            ingress
                .record_activation_failure(reason)
                .map_err(ingress_error)?;
        }
        Ok(())
    }

    /// Remove only permanently revoked and stopped channels after their desired
    /// configuration was deleted. Source evidence and quota leases are dropped
    /// with the registered points; northward model consumers receive removals.
    pub(crate) fn remove_revoked_channels(&self, channel_ids: &[i32]) -> NGResult<()> {
        let affected = channel_ids.iter().copied().collect::<HashSet<_>>();
        for channel_id in &affected {
            if self.runtime.candidates.contains_key(channel_id) {
                return Err(NGError::ShutdownError(format!(
                    "Channel {channel_id} still owns an uninstalled candidate"
                )));
            }
            let previous = self
                .runtime
                .index
                .channels
                .get(channel_id)
                .map(|channel| (Arc::clone(&channel.ingress), channel.driver.clone()));
            if let Some((ingress, driver)) = previous {
                if !ingress.is_revoked().map_err(ingress_error)? {
                    return Err(invalid("channel removal requires revoked ingress"));
                }
                if !ingress.shutdown_confirmed().map_err(ingress_error)? {
                    return Err(invalid(
                        "channel removal requires confirmed driver shutdown",
                    ));
                }
                let state = driver.subscribe_connection_state();
                if !matches!(state.borrow().phase, Phase::Disconnected | Phase::Failed) {
                    return Err(invalid(
                        "channel removal requires the previous driver to stop",
                    ));
                }
            }
        }
        let device_ids = self
            .runtime
            .index
            .devices
            .iter()
            .filter(|device| affected.contains(&device.config.channel_id()))
            .map(|device| *device.key())
            .collect::<Vec<_>>();
        let mut removed = Vec::new();
        for device_id in device_ids {
            if let Some((_, device)) = self.runtime.index.devices.remove(&device_id) {
                self.runtime
                    .index
                    .device_name_index
                    .remove_if(device.config.device_name(), |_, id| *id == device_id);
                if let Some(points) = self.runtime.index.remove_device_points(device_id) {
                    for point in points.iter() {
                        self.runtime.index.remove_point_by_id(point.id());
                    }
                    let _ = self
                        .runtime
                        .index
                        .runtime_delta_tx
                        .send(RuntimeDelta::PointsChanged {
                            device: Arc::clone(&device.config),
                            added: Vec::new(),
                            updated: Vec::new(),
                            removed: points.iter().cloned().collect(),
                        });
                }
                if let Some((_, actions)) = self.runtime.index.device_actions.remove(&device_id) {
                    let _ =
                        self.runtime
                            .index
                            .runtime_delta_tx
                            .send(RuntimeDelta::ActionsChanged {
                                device: Arc::clone(&device.config),
                                added: Vec::new(),
                                updated: Vec::new(),
                                removed: actions.entries.to_vec(),
                            });
                }
                removed.push(device.config);
            }
        }
        let retired_channels: Vec<i32> = affected.iter().copied().collect();
        let retired_devices = self
            .runtime
            .slot_directory
            .retire_channels(&retired_channels);
        self.runtime.dirty_queue.retire_devices(&retired_devices);
        for channel_id in affected {
            self.runtime.index.channel_devices.remove(&channel_id);
            if let Some((_, channel)) = self.runtime.index.channels.remove(&channel_id) {
                channel.ingress.retire_state_store();
                self.metrics_hub
                    .unregister_southward_channel_metrics(channel_id, &channel.driver_label);
                self.metrics_hub
                    .unregister_control_channel_metrics(channel_id, &channel.driver_label);
                channel.ingress.notify();
            }
        }
        self.refresh_topology_metrics();
        let _ = self
            .runtime
            .index
            .runtime_delta_tx
            .send(RuntimeDelta::DevicesChanged {
                added: Vec::new(),
                updated: Vec::new(),
                removed,
                status_changed: Vec::new(),
            });
        Ok(())
    }

    /// Replace complete affected channel topologies while every source/write
    /// gate is closed. Removal of all old bindings precedes every insertion, so
    /// moving a device or point across channels cannot delete its new binding.
    /// Ordinary index readers may observe this inactive installation phase;
    /// this method does not claim a transaction spanning independent DashMaps.
    fn check_install_batch(&self, prepared: &[PreparedChannelActivation]) -> NGResult<()> {
        let affected = prepared
            .iter()
            .map(PreparedChannelActivation::channel_id)
            .collect::<HashSet<_>>();
        if affected.len() != prepared.len() {
            return Err(invalid("duplicate channel in activation batch"));
        }
        let mut device_ids = HashSet::new();
        let mut device_names = HashSet::new();
        let mut point_ids = HashSet::new();
        for channel in prepared {
            let channel_id = channel.channel_id();
            let previous = self
                .runtime
                .index
                .channels
                .get(&channel_id)
                .map(|channel| (Arc::clone(&channel.ingress), channel.driver.clone()));
            if let Some((ingress, driver)) = previous {
                if !ingress.is_revoked().map_err(ingress_error)? {
                    return Err(invalid("activation requires a revoked old ingress"));
                }
                if !ingress.shutdown_confirmed().map_err(ingress_error)? {
                    return Err(invalid("activation requires confirmed driver shutdown"));
                }
                let state = driver.subscribe_connection_state();
                if !matches!(state.borrow().phase, Phase::Disconnected | Phase::Failed) {
                    return Err(invalid(
                        "activation requires the previous driver to be stopped",
                    ));
                }
            }
            for device in &channel.devices {
                let device_id = device.device.id();
                if !device_ids.insert(device_id)
                    || !device_names.insert(device.device.device_name().to_string())
                {
                    return Err(invalid("duplicate device binding in activation batch"));
                }
                if self
                    .runtime
                    .index
                    .devices
                    .get(&device_id)
                    .is_some_and(|old| !affected.contains(&old.config.channel_id()))
                {
                    return Err(invalid("device move omitted its previous channel"));
                }
                if let Some(old_id) = self
                    .runtime
                    .index
                    .device_name_index
                    .get(device.device.device_name())
                    .map(|entry| *entry.value())
                {
                    if self
                        .runtime
                        .index
                        .devices
                        .get(&old_id)
                        .is_some_and(|old| !affected.contains(&old.config.channel_id()))
                    {
                        return Err(invalid("device name conflicts with an unaffected channel"));
                    }
                }
                for point in &device.points {
                    if !point_ids.insert(point.id()) {
                        return Err(invalid("duplicate point in activation batch"));
                    }
                    if self
                        .runtime
                        .index
                        .point_entries_by_id
                        .get(&point.id())
                        .is_some_and(|old| !affected.contains(&old.meta.channel_id))
                    {
                        return Err(invalid("point move omitted its previous channel"));
                    }
                }
            }
        }
        self.runtime
            .slot_directory
            .check_capacity(prepared.len(), device_ids.len(), point_ids.len())
            .map_err(|error| NGError::InvalidStateError(error.to_string()))?;
        Ok(())
    }

    /// Pure preflight. Rejection hands candidate ownership back for cleanup.
    pub(crate) fn validate_install_batch(
        &self,
        prepared: Vec<PreparedChannelActivation>,
    ) -> Result<ValidatedChannelInstallation, Box<ChannelInstallRejection>> {
        match self.check_install_batch(&prepared) {
            Ok(()) => Ok(ValidatedChannelInstallation { channels: prepared }),
            Err(error) => Err(Box::new(ChannelInstallRejection { error, prepared })),
        }
    }

    /// Confirm cleanup before releasing candidates. Failed or cancelled cleanup
    /// leaves the runtime's unique candidate slot occupied and quarantined.
    pub(crate) async fn discard_prepared_channel_activations(
        &self,
        prepared: Vec<PreparedChannelActivation>,
    ) -> NGResult<()> {
        let mut failures = Vec::new();
        for mut candidate in prepared {
            let channel_id = candidate.channel_id();
            let deadline = TimeInstant::now()
                + Duration::from_millis(
                    candidate
                        .instance
                        .config
                        .connection_policy()
                        .connect_timeout_ms
                        .max(1),
                );
            match stop_candidate(&candidate.instance, deadline).await {
                Ok(()) => {
                    candidate.reservation.release();
                    self.unregister_candidate_metrics(channel_id, &candidate.instance.driver_label);
                }
                Err(error) => failures.push(format!("channel {channel_id}: {error}")),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(NGError::ShutdownError(failures.join("; ")))
        }
    }

    /// Explicit shutdown retries only quarantined candidates. An active
    /// preparation remains owned by its coordinator and blocks full shutdown.
    pub(super) async fn stop_quarantined_candidates(&self, deadline: TimeInstant) -> NGResult<()> {
        let mut failures = Vec::new();
        let mut candidates = Vec::new();
        for entry in self.runtime.candidates.iter() {
            match entry.value() {
                ChannelCandidateState::Owned {
                    instance,
                    quarantined: true,
                } => candidates.push((**instance).clone()),
                _ => failures.push(format!(
                    "channel {}: candidate preparation is still in progress",
                    entry.key()
                )),
            }
        }
        for candidate in candidates {
            let channel_id = candidate.config.id();
            match stop_candidate(&candidate, deadline).await {
                Ok(()) => {
                    self.runtime.candidates.remove_if(&channel_id, |_, state| {
                        matches!(state, ChannelCandidateState::Owned { instance, quarantined: true }
                            if instance.driver.same_instance(&candidate.driver))
                    });
                    self.unregister_candidate_metrics(channel_id, &candidate.driver_label);
                }
                Err(error) => failures.push(format!("channel {channel_id}: {error}")),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(NGError::ShutdownError(failures.join("; ")))
        }
    }

    fn unregister_candidate_metrics(&self, channel_id: i32, driver_label: &Arc<str>) {
        let shared_with_installed = self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .is_some_and(|channel| channel.driver_label == *driver_label);
        if !shared_with_installed {
            self.metrics_hub
                .unregister_southward_channel_metrics(channel_id, driver_label);
            self.metrics_hub
                .unregister_control_channel_metrics(channel_id, driver_label);
        }
    }

    /// Atomically install a preflighted batch with all source and write gates closed.
    ///
    /// Allocates every generational slot and constructs every `ChannelStateStore` BEFORE
    /// retiring or removing any old generation. If any slot allocation or store construction
    /// fails, live topology and directory state remain untouched and candidate ownership is
    /// returned inside [`ChannelInstallRejection`] for deterministic cleanup.
    pub(crate) fn install_channel_activations(
        &self,
        validated: ValidatedChannelInstallation,
    ) -> Result<Vec<i32>, Box<ChannelInstallRejection>> {
        let mut prepared = validated.channels;
        let mut empty_states: Vec<Option<PreparedEmptyVersion>> = prepared
            .iter_mut()
            .map(|item| item.empty_state.take())
            .collect();
        let channel_names: Vec<String> = prepared
            .iter()
            .map(|item| item.instance.config.name().to_string())
            .collect();
        let retained_budgets: Vec<Arc<ChannelRetainedBudget>> = prepared
            .iter()
            .map(|item| Arc::clone(item.instance.ingress.retained_budget()))
            .collect();

        let activation_result = {
            let inputs: Vec<ChannelActivationInput<'_>> = prepared
                .iter()
                .zip(channel_names.iter())
                .map(|(item, channel_name)| {
                    let activation_devices: Vec<DeviceActivationInput<'_>> = item
                        .devices
                        .iter()
                        .map(|device| DeviceActivationInput {
                            device: device.device.as_ref(),
                            points: &device.points,
                        })
                        .collect();
                    ChannelActivationInput {
                        channel_id: item.channel_id(),
                        channel_name: channel_name.as_str(),
                        report_type: item.instance.config.report_type(),
                        devices: activation_devices,
                    }
                })
                .collect();

            self.runtime.slot_directory.activate_channels_atomic(
                inputs,
                |idx, topology| -> Result<Arc<ChannelStateStore>, AtomicInstallError> {
                    let empty_state = empty_states[idx].take().ok_or_else(|| {
                        AtomicInstallError::Runtime(NGError::InvalidStateError(
                            "prepared empty channel state missing during atomic install".into(),
                        ))
                    })?;
                    let store = ChannelStateStore::from_prepared(
                        empty_state,
                        Arc::clone(topology),
                        self.runtime.retained_memory.clone(),
                        Arc::clone(&self.runtime.dirty_queue),
                        Arc::clone(&self.runtime.ingress_bytes),
                        Arc::clone(&retained_budgets[idx]),
                    )
                    .map_err(|error| AtomicInstallError::Runtime(NGError::from(error)))?;
                    Ok(Arc::new(store))
                },
            )
        };

        let batch = match activation_result {
            Ok(batch) => batch,
            Err(error) => {
                for (item, empty_state) in prepared.iter_mut().zip(empty_states) {
                    item.empty_state = empty_state;
                }
                return Err(Box::new(ChannelInstallRejection {
                    error: error.into_ng_error(),
                    prepared,
                }));
            }
        };

        let affected = prepared
            .iter()
            .map(PreparedChannelActivation::channel_id)
            .collect::<HashSet<_>>();
        let old_device_ids = self
            .runtime
            .index
            .devices
            .iter()
            .filter(|entry| affected.contains(&entry.config.channel_id()))
            .map(|entry| *entry.key())
            .collect::<Vec<_>>();
        let mut removed_devices = Vec::with_capacity(old_device_ids.len());
        let mut removals = Vec::new();
        for device_id in old_device_ids {
            if let Some((_, old)) = self.runtime.index.devices.remove(&device_id) {
                self.runtime
                    .index
                    .device_name_index
                    .remove_if(old.config.device_name(), |_, id| *id == device_id);
                if let Some(points) = self.runtime.index.remove_device_points(device_id) {
                    for point in points.iter() {
                        self.runtime.index.remove_point_by_id(point.id());
                    }
                    removals.push(RuntimeDelta::PointsChanged {
                        device: Arc::clone(&old.config),
                        added: Vec::new(),
                        updated: Vec::new(),
                        removed: points.iter().cloned().collect(),
                    });
                }
                if let Some((_, actions)) = self.runtime.index.device_actions.remove(&device_id) {
                    removals.push(RuntimeDelta::ActionsChanged {
                        device: Arc::clone(&old.config),
                        added: Vec::new(),
                        updated: Vec::new(),
                        removed: actions.entries.to_vec(),
                    });
                }
                removed_devices.push(old.config);
            }
        }
        for channel_id in &affected {
            self.runtime.index.channel_devices.remove(channel_id);
            if let Some((_, old_channel)) = self.runtime.index.channels.remove(channel_id) {
                old_channel.ingress.retire_state_store();
            }
        }

        let topo_refs: Vec<&ChannelTopologySnapshot> = batch
            .outcomes
            .iter()
            .map(|(topology, _)| topology.as_ref())
            .collect();
        self.runtime.dirty_queue.activate_batch(
            &topo_refs,
            &batch.retired_devices,
            batch.device_slot_capacity,
        );

        let mut additions = Vec::new();
        let mut added_devices = Vec::new();
        let mut installed = Vec::with_capacity(prepared.len());
        for ((mut prepared, channel_name), (_, store)) in
            prepared.into_iter().zip(channel_names).zip(batch.outcomes)
        {
            let channel_id = prepared.channel_id();
            let driver = prepared.instance.driver.clone();
            let notify = Arc::clone(&prepared.instance.ingress);
            prepared.instance.ingress.bind_state_store(store);

            for device in prepared.devices {
                let id = device.device.id();
                self.runtime.index.devices.insert(
                    id,
                    DeviceInstance {
                        status: device.device.status(),
                        config: Arc::clone(&device.device),
                        state: DeviceState::Inactive,
                        driver: driver.clone(),
                        last_collection: None,
                        last_data_change: None,
                        created_at: Utc::now(),
                    },
                );
                self.runtime
                    .index
                    .device_name_index
                    .insert(Arc::from(device.device.device_name()), id);
                self.runtime.index.add_device_to_channel(channel_id, id);
                for point in &device.points {
                    self.runtime.index.upsert_point_entry(
                        &channel_name,
                        &device.device,
                        point,
                        None,
                    );
                }
                additions.push(RuntimeDelta::PointsChanged {
                    device: Arc::clone(&device.device),
                    added: device.points.clone(),
                    updated: Vec::new(),
                    removed: Vec::new(),
                });
                additions.push(RuntimeDelta::ActionsChanged {
                    device: Arc::clone(&device.device),
                    added: device.actions.entries.to_vec(),
                    updated: Vec::new(),
                    removed: Vec::new(),
                });
                self.runtime.index.set_device_points(id, device.points);
                self.runtime.index.device_actions.insert(id, device.actions);
                added_devices.push(device.device);
            }
            prepared
                .instance
                .prom
                .install_devices(prepared.device_metrics);
            self.runtime
                .index
                .channels
                .insert(channel_id, prepared.instance);
            prepared.reservation.release();
            installed.push(channel_id);
            notify.notify();
        }
        self.refresh_topology_metrics();
        // RuntimeDelta now informs read-only northward model consumers only.
        // No old southward driver receives a mutable configuration delta.
        let _ = self
            .runtime
            .index
            .runtime_delta_tx
            .send(RuntimeDelta::DevicesChanged {
                added: Vec::new(),
                updated: Vec::new(),
                removed: removed_devices,
                status_changed: Vec::new(),
            });
        for delta in removals {
            let _ = self.runtime.index.runtime_delta_tx.send(delta);
        }
        let _ = self
            .runtime
            .index
            .runtime_delta_tx
            .send(RuntimeDelta::DevicesChanged {
                added: added_devices,
                updated: Vec::new(),
                removed: Vec::new(),
                status_changed: Vec::new(),
            });
        for delta in additions {
            let _ = self.runtime.index.runtime_delta_tx.send(delta);
        }
        Ok(installed)
    }

    /// Await real protocol initialization. Failure permanently fences and stops
    /// the candidate, preventing a late Ready after an activation error.
    pub(crate) async fn start_activated_channel(
        &self,
        channel_id: i32,
        timeout_ms: u64,
    ) -> NGResult<ChannelActivationState> {
        let (enabled, ingress) = self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .map(|channel| {
                (
                    channel.status == Status::Enabled,
                    Arc::clone(&channel.ingress),
                )
            })
            .ok_or_else(|| invalid("activation channel is absent"))?;
        if !enabled {
            return Ok(ChannelActivationState::Disabled);
        }
        let result = self
            .start_channel(channel_id, StartPolicy::SyncWaitConnected { timeout_ms })
            .await;
        if let Err(error) = result {
            self.revoke_channel_ingress(channel_id)?;
            let stop_result = self.stop_revoked_channel(channel_id).await;
            ingress
                .record_activation_failure(&error.to_string())
                .map_err(ingress_error)?;
            if let Err(stop_error) = stop_result {
                return Err(NGError::DriverError(format!(
                    "activation failed: {error}; stopping candidate failed: {stop_error}"
                )));
            }
            return Err(error);
        }
        Ok(ChannelActivationState::Ready)
    }
}

/// Bound candidate cleanup while retaining the owner if the future is cancelled.
async fn stop_candidate(instance: &ChannelInstance, deadline: TimeInstant) -> NGResult<()> {
    time::timeout_at(deadline, instance.driver.stop())
        .await
        .map_err(|_| {
            NGError::ShutdownError(
                "Candidate did not retire before its original shutdown deadline".into(),
            )
        })?
        .map_err(|error| NGError::ShutdownError(error.to_string()))?;
    let state = instance.driver.subscribe_connection_state();
    if !matches!(state.borrow().phase, Phase::Disconnected | Phase::Failed) {
        return Err(NGError::ShutdownError(
            "Candidate did not reach a stopped connection state".into(),
        ));
    }
    Ok(())
}

/// Preserve a retryable native admission refusal while classifying invalid topology.
pub(crate) fn topology_validation_error(error: NGError) -> NGError {
    match &error {
        NGError::IoError(source) if source.kind() == StdErrorKind::OutOfMemory => error,
        NGError::DataAdmission
        | NGError::Engineering(EngineeringError::Capacity(_))
        | NGError::ResourceExhausted(_)
        | NGError::ServiceUnavailable
        | NGError::ConfigurationError(_) => error,
        _ => NGError::ConfigurationError(error.to_string()),
    }
}

fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.to_string())
}
fn material_error(error: DriverError) -> NGError {
    let error = match error {
        DriverError::ConfigurationError(message) | DriverError::ValidationError(message) => {
            MaterialError::Invalid(message)
        }
        DriverError::ResourceExhausted { resource } => MaterialError::Capacity(resource),
        DriverError::Timeout(_) => MaterialError::Deadline,
        DriverError::ServiceUnavailable => MaterialError::Unavailable,
        other => MaterialError::Native(other.to_string()),
    };
    error.into()
}
fn driver_error(error: DriverError) -> NGError {
    NGError::DriverError(error.to_string())
}
fn ingress_error(error: IngressError) -> NGError {
    NGError::InvalidStateError(error.to_string())
}
