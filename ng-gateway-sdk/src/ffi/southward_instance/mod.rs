//! Construct the native driver with its original channel model and installed host services.

pub mod collection;
pub mod control;

use super::{
    abi::{
        NgFactoryHandle, NgNativeObject, NgOperationHandle, NgOperationRequest, NgReadExtension,
        NgSampleGeneration, NgSessionCapabilities, NgSouthwardDevice, NgSouthwardInstanceRequest,
        NgSouthwardSchedule, NG_FACTORY_CREATE_SOUTHWARD, NG_OBJECT_SOUTHWARD_INSTANCE,
        NG_SOUTHWARD_START, NG_SOUTHWARD_STOP, NG_STATUS_CONFIGURATION, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SAMPLE_UNAVAILABLE, NG_STATUS_SHUTDOWN_INCOMPLETE,
    },
    budget::HostBudget,
    factory::Factory,
    lifecycle::{NativeLifecycle, TransitionError},
    object::{self, DriverModel, OfferedObject},
    observer::{NativeObserver, NativeObserverFactory},
    operation::{self, AcknowledgementMode, Reply},
    owned,
    revocation::NativeRevocationAuthority,
    runtime::LibraryBinding,
    sample_ingress::NativeSampleIngress,
    southward_material,
    transport_meter::NativeTransportMeter,
};
use crate::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, PreparedShared, Shared},
    capability::Definition,
    error::DriverError,
    ffi::{abi, owned::Prepared},
    installation::InstallationRoot,
    southward::{
        commissioning::ReadExtension, model::SouthwardInitContext,
        transport::ethernet::EthernetCaptureRegistry, Driver, DriverFactory, RuntimeChannel,
        RuntimeDevice, RuntimePoint,
    },
};

use std::{
    alloc::Layout,
    collections::HashMap,
    mem::size_of,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
    sync::Arc,
};

/// An actual driver. Retire the underlying component before its installed storage.
pub(super) struct DriverInstance {
    pub(super) driver: Shared<dyn Driver>,
    pub(super) binding: LibraryBinding,
    pub(super) generation: u64,
    pub(super) capabilities: &'static [Definition],
    pub(super) channel_id: i32,
    pending: ByteBudget,
    pub(super) lifecycle: NativeLifecycle,
    _installed: Shared<DataLease>,
    // Keep model arrays and their category until the driver itself retires.
    model_storage: DataLease,
}

impl DriverInstance {
    /// # Safety
    /// The exact issuing table created this driver's retained object.
    pub(super) unsafe fn borrow<'a>(raw: NgNativeObject) -> Option<&'a Shared<Self>> {
        if raw.kind != NG_OBJECT_SOUTHWARD_INSTANCE || raw.reserved != 0 {
            return None;
        }
        // SAFETY: The caller retains the handle from the issuing image during the borrow.
        unsafe { owned::borrow(raw.handle) }
    }
}

struct Models {
    budget: ByteBudget,
    channel: Arc<dyn RuntimeChannel>,
    devices: Vec<Arc<dyn RuntimeDevice>>,
    points: HashMap<i32, Vec<Arc<dyn RuntimePoint>>>,
}

impl Models {
    /// # Safety
    /// All device and point controls are verified original objects immutably retained by the host.
    unsafe fn copy(
        model: NgNativeObject,
        devices: *const NgSouthwardDevice,
        count: u64,
        installed: &DataLease,
    ) -> Result<Self, u32> {
        let original = installed.budget();
        // SAFETY: The installing host retains this same-image channel through dispatch.
        let Some(DriverModel::Channel(channel)) = (unsafe { object::driver_model(model) }) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The installing peer lends the complete topology through this synchronous copy.
        let offered = unsafe { view(devices, count, original.limit()) }?;
        let mut devices = Buffer::try_with_capacity(original, offered.len())
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let mut points = HashMap::new();
        if !offered.is_empty() {
            reserve_point_map(installed, offered.len())?;
            points
                .try_reserve(offered.len())
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        }
        for entry in offered {
            // SAFETY: Every object belongs to the same original converter and is retained here.
            let Some(DriverModel::Device(device)) = (unsafe { object::driver_model(entry.device) })
            else {
                return Err(NG_STATUS_INVALID_BUFFER);
            };
            if device.channel_id() != channel.id() || points.contains_key(&device.id()) {
                return Err(NG_STATUS_CONFIGURATION);
            }
            // SAFETY: The same original host lends this complete point array through dispatch.
            let observations = unsafe { view(entry.points, entry.point_count, original.limit()) }?;
            let mut items = Buffer::try_with_capacity(original, observations.len())
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
            for object in observations {
                // SAFETY: The original host retains every verified native point through dispatch.
                let Some(DriverModel::Point(point)) = (unsafe { object::driver_model(*object) })
                else {
                    return Err(NG_STATUS_INVALID_BUFFER);
                };
                if point.device_id() != device.id() {
                    return Err(NG_STATUS_CONFIGURATION);
                }
                items
                    .try_push_with(|| Arc::clone(point))
                    .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
            }
            let items = items
                .transfer(installed)
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
            points.insert(device.id(), items);
            devices
                .try_push_with(|| Arc::clone(device))
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        }
        Ok(Self {
            budget: original.clone(),
            channel: Arc::clone(channel),
            devices: devices
                .transfer(installed)
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?,
            points,
        })
    }
}

fn reserve_point_map(installed: &DataLease, devices: usize) -> Result<(), u32> {
    let buckets = devices
        .max(4)
        .checked_next_power_of_two()
        .and_then(|slots| slots.checked_mul(2))
        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
    let entry = Layout::new::<(i32, Vec<Arc<dyn RuntimePoint>>)>()
        .extend(Layout::new::<u8>())
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
        .0
        .pad_to_align();
    let bytes = buckets
        .checked_mul(entry.size())
        .and_then(|bytes| bytes.checked_add(16))
        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
    installed.grow(bytes).map_err(|_| NG_STATUS_RESOURCE_LIMIT)
}

pub(super) fn reserve_arc<T>(installed: &DataLease) -> Result<(), u32> {
    let layout = Layout::new::<[usize; 2]>()
        .extend(Layout::new::<T>())
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
        .0
        .pad_to_align();
    installed
        .grow(layout.size())
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)
}

/// # Safety
/// All service callbacks come from the same original installed channel.
unsafe fn install(
    request: &NgSouthwardInstanceRequest,
    root: &InstallationRoot,
    original: &ByteBudget,
    installed: &DataLease,
    models: Models,
) -> Result<SouthwardInitContext, u32> {
    let offered = request.request.input.objects[1];
    let prepared = if offered.is_absent() {
        None
    } else {
        // SAFETY: The original host retains the exact same-image material alongside its channel.
        let material =
            unsafe { southward_material::borrow(offered) }.ok_or(NG_STATUS_INVALID_BUFFER)?;
        if !material.resources().accepts(models.channel.as_ref()) {
            return Err(NG_STATUS_CONFIGURATION);
        }
        Some(material.clone())
    };
    reserve_arc::<NativeRevocationAuthority>(installed)?;
    reserve_arc::<EthernetCaptureRegistry>(installed)?;
    reserve_arc::<NativeSampleIngress>(installed)?;
    reserve_arc::<NativeTransportMeter>(installed)?;
    reserve_arc::<NativeObserver>(installed)?;
    reserve_arc::<NativeObserverFactory>(installed)?;
    // SAFETY: The installing channel retains the exact complete original service bundle.
    let (pending, revocations, ethernet, ingress, transport, observer) = unsafe {
        let pending =
            HostBudget::from_abi(request.pending_ingress).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        let pending = ByteBudget::from_host(pending).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        (
            pending.clone(),
            NativeRevocationAuthority::from_abi(request.revocations, original)?,
            EthernetCaptureRegistry::from_abi(request.ethernet)?,
            NativeSampleIngress::from_abi(
                request.generations,
                request.samples,
                request.work,
                pending,
            )?,
            NativeTransportMeter::from_abi(request.transport)?,
            NativeObserver::from_abi(request.observer, original)?,
        )
    };
    Ok(SouthwardInitContext {
        installation_root: root.clone(),
        allocation_budget: original.clone(),
        model_budget: models.budget,
        pending_ingress: pending,
        prepared,
        revocations: Arc::new(revocations),
        ethernet_captures: Arc::new(ethernet),
        devices: models.devices,
        points_by_device: models.points,
        channel_id: models.channel.id(),
        runtime_channel: models.channel,
        ingress: Arc::new(ingress),
        transport_meter: Arc::new(transport),
        observer_factory: Arc::new(NativeObserverFactory::from(observer)),
    })
}

/// Create the actual unstarted driver on the runtime belonging to the issuing image.
///
/// # Safety
/// The original factory, topology, installed services and output stay live throughout dispatch.
pub unsafe extern "C" fn create(
    handle: NgFactoryHandle,
    request: NgSouthwardInstanceRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host lends this result exclusively through dispatch.
    unsafe { output.write(ptr::null_mut()) };
    let operation = &request.request;
    if operation.operation != NG_FACTORY_CREATE_SOUTHWARD
        || operation.reserved != 0
        || operation.key.id == 0
        || operation.key.generation == 0
        || !operation.input.bytes.is_absent()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The verified issuing table uses this exact original driver factory type.
    let Some(factory) = (unsafe { owned::borrow::<Factory<Shared<dyn DriverFactory>>>(handle) })
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        let original = factory.binding.budget();
        let Ok(storage) = Prepared::<Shared<DriverInstance>>::new(original) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let Ok(instance) = PreparedShared::<DriverInstance>::try_new(original) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let Ok(installed) = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        }) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let model_storage = DataLease::from(ByteLease::new(factory.model_budget.clone()));
        // SAFETY: Every raw topology object and slice stays retained during this copy.
        let models = match unsafe {
            Models::copy(
                request.request.input.objects[0],
                request.devices,
                request.device_count,
                &model_storage,
            )
        } {
            Ok(models) => models,
            Err(code) => return code,
        };
        // SAFETY: The complete original service bundle remains installed during retention.
        let context = match unsafe {
            install(
                &request,
                factory.binding.installation_root(),
                original,
                &installed,
                models,
            )
        } {
            Ok(context) => context,
            Err(code) => return code,
        };
        let channel_id = context.channel_id;
        let pending = context.pending_ingress.clone();
        let binding = factory.binding.clone();
        let generation = request.request.key.generation;
        let driver_factory = factory.value.clone();
        let capabilities = driver_factory.capabilities();
        // SAFETY: The original peer retains the request and receiving contexts through admission.
        unsafe {
            operation::start(
                factory.binding.handle(),
                original,
                request.request,
                output,
                AcknowledgementMode::Direct,
                move |input, cancellation| async move {
                    drop(input);
                    let created = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => return Reply::status(abi::NG_STATUS_CANCELLED),
                        driver = driver_factory.create_driver(context) => driver,
                    };
                    match created {
                        Ok(driver) => match instance.initialize(DriverInstance {
                            driver,
                            binding,
                            generation,
                            capabilities,
                            channel_id,
                            pending,
                            lifecycle: NativeLifecycle::default(),
                            _installed: installed,
                            model_storage,
                        }) {
                            Ok(instance) => {
                                Reply::offered(OfferedObject::southward_instance(storage, instance))
                            }
                            Err(_) => Reply::status(NG_STATUS_RESOURCE_LIMIT),
                        },
                        Err(error) => driver_failure(error, binding.budget()),
                    }
                },
            )
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Borrow the original driver and an optional device while reading its collection schedule.
///
/// # Safety
/// The exact same-image driver, optional device and exclusive result stay live through the call.
pub unsafe extern "C" fn schedule(
    raw: NgNativeObject,
    generation: u64,
    device: NgNativeObject,
    output: *mut NgSouthwardSchedule,
) -> u32 {
    if output.is_null()
        || !output.is_aligned()
        || raw.kind != NG_OBJECT_SOUTHWARD_INSTANCE
        || raw.reserved != 0
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host exclusively lends the result and keeps both opaque objects alive.
    unsafe { output.write(NgSouthwardSchedule::default()) };
    // SAFETY: This issuing table stores the exact typed driver behind the retained handle.
    let Some(instance) = (unsafe { owned::borrow::<Shared<DriverInstance>>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if generation != instance.generation {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let group = if device.is_absent() {
            None
        } else {
            // SAFETY: The original factory issued this exact retained device model.
            let Some(DriverModel::Device(device)) = (unsafe { object::driver_model(device) })
            else {
                return Err(NG_STATUS_INVALID_BUFFER);
            };
            if device.channel_id() != instance.channel_id {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            instance.driver.collection_group_key(device.as_ref())
        };
        Ok(NgSouthwardSchedule {
            max_concurrency: instance.driver.collector_concurrency_profile().get() as u64,
            group: group.map_or([0; 16], |value| value.0),
            group_present: u32::from(group.is_some()),
            reserved: 0,
        })
    }));
    match result {
        Ok(Ok(value)) => {
            // SAFETY: The host still lends this result exclusively.
            unsafe { output.write(value) };
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// Swap one read-only mapping at the receive boundary without reopening the transport.
///
/// # Safety
/// The host retains all models and lends the context and publish callback exclusively
/// on this thread until return. The callback publishes a complete host root or rejects it.
pub unsafe extern "C" fn extend_reads(raw: NgNativeObject, input: NgReadExtension) -> u32 {
    if input.context.is_null() || input.device_count == 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Ok(expected) = input.expected.try_into() else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Some(publish) = input.publish else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The original instance object belongs to this verified issuing table.
    let Some(instance) = (unsafe { DriverInstance::borrow(raw) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if instance.generation != input.generation {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let status = catch_unwind(AssertUnwindSafe(|| {
        let Some(_guard) = instance.lifecycle.try_running() else {
            return abi::NG_STATUS_BUSY;
        };
        let storage = DataLease::from(ByteLease::new(instance.model_storage.budget().clone()));
        // SAFETY: Same-image typed objects are retained until the host call has finished.
        let models = match unsafe {
            Models::copy(input.channel, input.devices, input.device_count, &storage)
        } {
            Ok(models) if models.channel.id() == instance.channel_id => models,
            Ok(_) => return NG_STATUS_CONFIGURATION,
            Err(status) => return status,
        };
        let mut published = None;
        let extension = ReadExtension {
            expected,
            channel: models.channel.as_ref(),
            devices: &models.devices,
            points: &models.points,
            model_budget: &models.budget,
        };
        let result = instance.driver.extend_reads(extension, &mut || {
            if published.is_some() {
                return Err(DriverError::ServiceUnavailable);
            }
            // SAFETY: No async operation or task can acquire this stack-borrowed callback.
            let code = unsafe { publish(input.context) };
            published = Some(code);
            if code == NG_STATUS_OK {
                Ok(())
            } else {
                Err(DriverError::ServiceUnavailable)
            }
        });
        match (result, published) {
            (Ok(()), Some(NG_STATUS_OK)) => NG_STATUS_OK,
            (_, Some(code)) if code != NG_STATUS_OK => code,
            (Err(DriverError::CapabilityNotSupported { .. }), None) => {
                abi::NG_STATUS_CAPABILITY_UNSUPPORTED
            }
            (Err(DriverError::DataAdmission), None) => NG_STATUS_RESOURCE_LIMIT,
            (Err(_), None) => NG_STATUS_CONFIGURATION,
            _ => NG_STATUS_PLUGIN_FAILURE,
        }
    }));
    status.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Query negotiated protocol capabilities for the active session at `expected_generation`.
///
/// # Safety
/// The exact same-image driver and exclusive output struct stay live through the call.
pub unsafe extern "C" fn capabilities(
    raw: NgNativeObject,
    generation: u64,
    expected_generation: NgSampleGeneration,
    output: *mut NgSessionCapabilities,
) -> u32 {
    if output.is_null()
        || !output.is_aligned()
        || raw.kind != NG_OBJECT_SOUTHWARD_INSTANCE
        || raw.reserved != 0
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Ok(expected_generation) = expected_generation.try_into() else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The host exclusively lends the result through this synchronous query.
    unsafe { output.write(NgSessionCapabilities::default()) };
    // SAFETY: This issuing table stores the exact typed driver behind the retained handle.
    let Some(instance) = (unsafe { owned::borrow::<Shared<DriverInstance>>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if generation != instance.generation {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        match instance.driver.session_capabilities(expected_generation) {
            Ok(Some(caps)) => Ok(NgSessionCapabilities {
                version: caps.version.get(),
                namespace_version: caps.namespace_version,
                pdu_bytes: caps.pdu_bytes,
                max_items_per_request: caps.max_items_per_request,
                max_in_flight_requests: caps.max_in_flight_requests,
                known: 1,
                reserved: [0; 5],
            }),
            Ok(None) => Ok(NgSessionCapabilities::default()),
            Err(DriverError::ServiceUnavailable) => Err(NG_STATUS_SAMPLE_UNAVAILABLE),
            Err(DriverError::ConfigurationError(_)) | Err(DriverError::ValidationError(_)) => {
                Err(NG_STATUS_CONFIGURATION)
            }
            Err(_) => Err(NG_STATUS_PLUGIN_FAILURE),
        }
    }));
    match result {
        Ok(Ok(value)) => {
            // SAFETY: The host still lends this result exclusively.
            unsafe { output.write(value) };
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// Dispatch actual lifecycle work on the driver image's original executor.
///
/// # Safety
/// The installing host retains the exact issued driver and its exclusive output through dispatch.
pub unsafe extern "C" fn run(
    raw: NgNativeObject,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The caller exclusively lends this result during dispatch.
    unsafe { output.write(ptr::null_mut()) };
    if raw.kind != NG_OBJECT_SOUTHWARD_INSTANCE
        || raw.reserved != 0
        || !matches!(request.operation, NG_SOUTHWARD_START | NG_SOUTHWARD_STOP)
        || !request.input.bytes.is_absent()
        || request
            .input
            .objects
            .iter()
            .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The same verified table originally issued this driver's typed storage.
    let Some(instance) = (unsafe { owned::borrow::<Shared<DriverInstance>>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if request.key.generation != instance.generation {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let opcode = request.operation;
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        let retained = instance.clone();
        // SAFETY: The exact source, operation receiver and raw output are leased through dispatch.
        unsafe {
            operation::start(
                instance.binding.handle(),
                instance.binding.budget(),
                request,
                output,
                AcknowledgementMode::Direct,
                move |input, _| async move {
                    drop(input);
                    let budget = retained.binding.budget();
                    if opcode == NG_SOUTHWARD_START {
                        match retained.lifecycle.start(|| retained.driver.start()).await {
                            Ok(()) => Reply::status(NG_STATUS_OK),
                            Err(TransitionError::Refused(code)) => Reply::status(code),
                            Err(TransitionError::Original(error)) => driver_failure(error, budget),
                        }
                    } else {
                        match retained.lifecycle.stop(|| retained.driver.stop()).await {
                            Ok(()) => Reply::status(NG_STATUS_OK),
                            Err(TransitionError::Refused(code)) => Reply::status(code),
                            Err(TransitionError::Original(error)) => Reply::diagnostic(
                                NG_STATUS_SHUTDOWN_INCOMPLETE,
                                budget,
                                format_args!("{error}"),
                            ),
                        }
                    }
                },
            )
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

fn driver_failure(error: DriverError, budget: &ByteBudget) -> Reply {
    match error {
        DriverError::DataAdmission | DriverError::ResourceExhausted { .. } => {
            Reply::status(NG_STATUS_RESOURCE_LIMIT)
        }
        DriverError::ConfigurationError(reason) | DriverError::ValidationError(reason) => {
            Reply::diagnostic(NG_STATUS_CONFIGURATION, budget, format_args!("{reason}"))
        }
        error => Reply::diagnostic(NG_STATUS_PLUGIN_FAILURE, budget, format_args!("{error}")),
    }
}

/// # Safety
/// The host lends this complete exact typed array through synchronous topology copying.
unsafe fn view<'a, T>(data: *const T, count: u64, limit: usize) -> Result<&'a [T], u32> {
    let length = usize::try_from(count).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    let bytes = length
        .checked_mul(size_of::<T>())
        .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
    if bytes > limit || bytes > isize::MAX as usize {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    if length == 0 {
        return Ok(&[]);
    }
    if data.is_null() || !data.is_aligned() {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    // SAFETY: The verified host retains the complete array across this synchronous borrow.
    Ok(unsafe { slice::from_raw_parts(data, length) })
}
