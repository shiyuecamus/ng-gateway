//! Host-side lifetime and result ownership of native asynchronous operations.

#[cfg(ng_measurement)]
use crate::collection_observation::{self, Event as CollectionEvent};
use crate::{
    budget::HostBudgetProvider,
    capability_invoke::CapabilityCallbacks,
    capability_response::CapabilityResponseProvider,
    collection::{CollectionCallbacks, ReceivedCollection, VisitCollection},
    control_progress::{ControlProgressProvider, HostControlContext},
    factory::FactoryError,
    northward_instance::{DeliveryQuote, NorthwardServices},
    plugin_identity::resident::ResidentImage,
    revocation::RevocationProvider,
    sample_batch::PendingIngress,
    southward_control::{ControlAuthority, ControlRequest, ResolveBinding, StartControl},
    southward_instance::{SouthwardDeviceObjects, SouthwardServices, SouthwardTopology},
    southward_material::{
        InstalledMaterialServices, MaterialCallbacks, MaterialRequest, RetainedBytes,
    },
    wire,
};
use bytes::Bytes;
use json_copy::CopyError;
use maitake_sync::{blocking::Mutex, spin::Spinlock, WaitQueue};
use ng_gateway_domain::{domain::control::ControlCapacity, json_copy};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::ControlBinding,
    generation::CapabilityVersion,
};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, PreparedShared, Shared},
};
use ng_gateway_sdk::{
    capability::{Context as CapabilityContext, Reply as CapabilityReply},
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity},
    control::ControlOutcome,
    delivery::{
        output::{Recorder, MAX_FRAME},
        DeliveryConfirmation, DeliveryFencing, DeliveryReceipt, DeliveryRequest,
    },
    error::{DriverError, DriverResult},
    ffi::{
        abi::{
            NgByteSlice, NgCapabilityInvokeRequest, NgCollectionIdentity, NgCollectionPlanCacheKey,
            NgCollectionPointSpec, NgCommissioningRequest, NgControlBindingView, NgControlOrigin,
            NgDeadline, NgDeliveryFencing, NgDeliveryReceipt, NgDriverModelIdentity,
            NgFactoryHandle, NgNativeObject, NgNorthwardInstanceRequest,
            NgNorthwardOperationRequest, NgOperationHandle, NgOperationInput, NgOperationKey,
            NgOperationOutcome, NgOperationReceiver, NgOperationRequest, NgPointKey,
            NgReadExtension, NgRetainedContext, NgSampleGeneration, NgSessionCapabilities,
            NgSouthwardCollectionPlan, NgSouthwardCollectionRequest, NgSouthwardControlRequest,
            NgSouthwardDevice, NgSouthwardInstanceRequest, NgSouthwardMaterialRequest,
            NgSouthwardSchedule, NG_CAPABILITY_INVOKE, NG_DELIVERY_APPLIED_LOCALLY,
            NG_DELIVERY_BROKER_ACKNOWLEDGED, NG_DELIVERY_NOT_APPLICABLE, NG_DELIVERY_RECEIPT_SIZE,
            NG_DELIVERY_TRANSPORT_FLUSHED, NG_FACTORY_COMMISSIONING_COMMAND,
            NG_FACTORY_COMMISSIONING_SESSION, NG_FACTORY_CONVERT_CONFIG,
            NG_FACTORY_CREATE_NORTHWARD, NG_FACTORY_CREATE_SOUTHWARD, NG_FACTORY_PREPARE_MATERIAL,
            NG_FACTORY_VALIDATE_TRANSITION, NG_FACTORY_VERIFY_MATERIAL,
            NG_NORTHWARD_ENCODING_CANONICAL_BINARY, NG_NORTHWARD_START, NG_NORTHWARD_STOP,
            NG_NORTHWARD_SUBMIT_DELIVERY, NG_NORTHWARD_WAIT_DELIVERY, NG_OBJECT_CAPABILITY_REPLY,
            NG_OBJECT_COLLECTION_OUTCOME, NG_OBJECT_COLLECTION_PLAN,
            NG_OBJECT_COMMISSIONING_SESSION, NG_OBJECT_DELIVERY_TICKET, NG_OBJECT_DRIVER_DEVICE,
            NG_OBJECT_NONE, NG_OBJECT_NORTHWARD_INSTANCE, NG_OBJECT_PLUGIN_CONFIG,
            NG_OBJECT_PREPARED_MATERIAL, NG_OBJECT_SOUTHWARD_INSTANCE, NG_SAMPLE_ATTRIBUTE_BATCH,
            NG_SAMPLE_TELEMETRY_BATCH, NG_SOUTHWARD_COLLECT, NG_SOUTHWARD_EXECUTE_CONTROL,
            NG_SOUTHWARD_START, NG_SOUTHWARD_STOP, NG_STATUS_CANCELLED, NG_STATUS_CONFIGURATION,
            NG_STATUS_CONTROL_AUTHORITY_REVOKED, NG_STATUS_CONTROL_STATE,
            NG_STATUS_DELIVERY_PAYLOAD, NG_STATUS_DELIVERY_UNSENT_TOO_LARGE, NG_STATUS_EXPIRED,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        capability_invoke::capability_status,
    },
    ingress::IngressGeneration,
    southward::{
        concurrency::CollectorConcurrencyProfile, types::DataPointType, CollectionGroupKey,
    },
};
#[cfg(ng_measurement)]
use std::{
    env,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
};
use std::{
    ffi::c_void,
    fmt::{Debug, Formatter, Result as FmtResult},
    io::ErrorKind as StdErrorKind,
    num::{NonZeroU64, NonZeroUsize},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self, NonNull},
    slice, str,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, time};
use uuid::Uuid;

/// Every callback must come from the same verified southward image.
#[derive(Clone, Copy)]
pub(crate) struct CommissioningCallbacks {
    pub(crate) extend: unsafe extern "C" fn(NgNativeObject, NgReadExtension) -> u32,
    pub(crate) features: unsafe extern "C" fn(NgFactoryHandle, *mut u64) -> u32,
    pub(crate) start: unsafe extern "C" fn(
        NgFactoryHandle,
        NgCommissioningRequest,
        *mut NgOperationHandle,
    ) -> u32,
}

#[derive(Clone, Copy)]
pub(crate) struct OperationCallbacks {
    pub(crate) start: Option<
        unsafe extern "C" fn(NgFactoryHandle, NgOperationRequest, *mut NgOperationHandle) -> u32,
    >,
    pub(crate) cancel: unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32,
    pub(crate) release: unsafe extern "C" fn(NgOperationHandle) -> u32,
    pub(crate) release_object: unsafe extern "C" fn(NgNativeObject) -> u32,
    pub(crate) create_northward: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgNorthwardInstanceRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub(crate) create_southward: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgSouthwardInstanceRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub(crate) run_southward: Option<
        unsafe extern "C" fn(NgNativeObject, NgOperationRequest, *mut NgOperationHandle) -> u32,
    >,
    pub(crate) southward_schedule: Option<
        unsafe extern "C" fn(NgNativeObject, u64, NgNativeObject, *mut NgSouthwardSchedule) -> u32,
    >,
    pub(crate) southward_session_capabilities: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            u64,
            NgSampleGeneration,
            *mut NgSessionCapabilities,
        ) -> u32,
    >,
    pub(crate) collection: Option<CollectionCallbacks>,
    pub(crate) control_binding: Option<ResolveBinding>,
    pub(crate) start_control: Option<StartControl>,
    pub(crate) capability: CapabilityCallbacks,
    pub(crate) material: Option<MaterialCallbacks>,
    pub(crate) commissioning: Option<CommissioningCallbacks>,
    pub(crate) run_northward: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            NgNorthwardOperationRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
}

/// The result of one native operation with any copied diagnostic charged to the host.
#[derive(Clone, Debug)]
pub struct OperationOutcome {
    pub status: u32,
    pub detail: Option<Shared<[u8]>>,
    pub detail_admission_failed: bool,
    pub object: Option<Shared<NativeObject>>,
    pub confirmation: Option<DeliveryReceipt>,
    pub driver_identity: Option<NgDriverModelIdentity>,
}

/// An accepted opaque object retained with its creating image and installed scope.
pub struct NativeObject {
    handle: NonNull<c_void>,
    kind: u32,
    release: unsafe extern "C" fn(NgNativeObject) -> u32,
    image: Arc<ResidentImage>,
    lifecycle: Option<InstanceLifecycle<NorthwardServices>>,
    delivery: Option<TicketRoute>,
    southward_lifecycle: Option<SouthwardLifecycle>,
    collection_visit: Option<VisitCollection>,
    #[cfg(ng_measurement)]
    observed_collection: Option<CollectionIdentity>,
    material_bytes: Option<RetainedBytes>,
}

struct InstanceLifecycle<Services: 'static> {
    original: ByteBudget,
    callbacks: OperationCallbacks,
    _services: Shared<Services>,
}

/// One stack frame with no ABI-visible Rust layout. No callback is retained.
struct PublicationBoundary<F> {
    action: Option<F>,
    result: Option<Result<(), FactoryError>>,
}

impl<F: FnOnce() -> Result<(), FactoryError>> PublicationBoundary<F> {
    fn request(
        &mut self,
        generation: u64,
        expected: IngressGeneration,
        channel: NgNativeObject,
        devices: &[NgSouthwardDevice],
    ) -> NgReadExtension {
        NgReadExtension {
            generation,
            expected: expected.into(),
            channel,
            devices: devices.as_ptr(),
            device_count: devices.len() as u64,
            context: ptr::from_mut(self).cast(),
            publish: Some(Self::commit),
        }
    }
    unsafe extern "C" fn commit(context: *mut c_void) -> u32 {
        // SAFETY: The sole synchronous caller retains the stack frame and lends it exclusively here.
        let Some(boundary) = (unsafe { context.cast::<Self>().as_mut() }) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let Some(action) = boundary.action.take() else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let result =
            catch_unwind(AssertUnwindSafe(action)).unwrap_or(Err(FactoryError::InvalidOutput));
        let code = if result.is_ok() {
            NG_STATUS_OK
        } else {
            NG_STATUS_RESOURCE_RETIRED
        };
        boundary.result = Some(result);
        code
    }
}

struct SouthwardLifecycle {
    original: ByteBudget,
    callbacks: OperationCallbacks,
    _services: Shared<SouthwardServices>,
    _topology: Shared<SouthwardTopology>,
}

struct TicketRoute {
    id: Uuid,
    observer: Option<Recorder>,
    original: ByteBudget,
    callbacks: OperationCallbacks,
}

/// One actual lifecycle call on the retaining native instance.
#[derive(Clone, Copy)]
pub enum LifecycleAction {
    Start,
    Stop,
}

impl NativeObject {
    /// # Safety
    /// The original converter transferred exclusive release of the verified object.
    pub(crate) unsafe fn converted(
        raw: NgNativeObject,
        release: unsafe extern "C" fn(NgNativeObject) -> u32,
        image: Arc<ResidentImage>,
    ) -> Result<Self, FactoryError> {
        let handle = NonNull::new(raw.handle).ok_or(FactoryError::InvalidOutput)?;
        Ok(Self {
            handle,
            kind: raw.kind,
            release,
            image,
            lifecycle: None,
            delivery: None,
            southward_lifecycle: None,
            collection_visit: None,
            #[cfg(ng_measurement)]
            observed_collection: None,
            material_bytes: None,
        })
    }

    /// The issued object kind.
    pub const fn kind(&self) -> u32 {
        self.kind
    }

    /// Read the issuing image's retained bytes for this exact immutable material.
    pub fn retained_material_bytes(&self) -> Result<usize, FactoryError> {
        let measure = self.material_bytes.ok_or(FactoryError::InvalidOutput)?;
        let mut bytes = 0;
        // SAFETY: The original material and its verified issuing image remain live.
        let status = unsafe { measure(self.borrow(), &mut bytes) };
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        usize::try_from(bytes).map_err(|_| FactoryError::InvalidOutput)
    }

    pub(crate) fn is_plugin_config_of(&self, image: &Arc<ResidentImage>) -> bool {
        self.kind == NG_OBJECT_PLUGIN_CONFIG && Arc::ptr_eq(&self.image, image)
    }

    pub(crate) fn is_driver_model_of(&self, image: &Arc<ResidentImage>, kind: u32) -> bool {
        self.kind == kind && Arc::ptr_eq(&self.image, image)
    }

    pub(crate) fn borrow(&self) -> NgNativeObject {
        NgNativeObject {
            handle: self.handle.as_ptr(),
            kind: self.kind,
            reserved: 0,
        }
    }

    /// Synchronize a host state change with a driver's local read projection. Only the
    /// original driver may call the provided closure, at most once, synchronously.
    pub fn extend_southward_reads(
        &self,
        generation: u64,
        expected: IngressGeneration,
        topology: &SouthwardTopology,
        publish: impl FnOnce() -> Result<(), FactoryError>,
    ) -> Result<(), FactoryError> {
        let native = self
            .southward_lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let api = native
            .callbacks
            .commissioning
            .ok_or(FactoryError::InvalidOutput)?;
        topology
            .validate_image(&self.image)
            .map_err(FactoryError::Status)?;
        let mut boundary = PublicationBoundary {
            action: Some(publish),
            result: None,
        };
        let code =
            SouthwardDeviceObjects::with_table(&topology.devices, &native.original, |devices| {
                let input =
                    boundary.request(generation, expected, topology.channel.borrow(), devices);
                // SAFETY: Inputs from the verified image and unaliased stack callback live through this call.
                unsafe { (api.extend)(self.borrow(), input) }
            })
            .map_err(FactoryError::Status)?;
        match (code, boundary.result) {
            (NG_STATUS_OK, Some(Ok(()))) => Ok(()),
            (_, Some(Err(error))) => Err(error),
            (code, None) if code != NG_STATUS_OK => Err(FactoryError::Status(code)),
            _ => Err(FactoryError::InvalidOutput),
        }
    }

    /// Read the actual driver's concurrency hint and optional connected group.
    pub fn southward_collection_schedule(
        &self,
        generation: u64,
        device: Option<&NativeObject>,
    ) -> Result<(CollectorConcurrencyProfile, Option<CollectionGroupKey>), FactoryError> {
        let native = self
            .southward_lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let read = native
            .callbacks
            .southward_schedule
            .ok_or(FactoryError::InvalidOutput)?;
        if device
            .is_some_and(|device| !device.is_driver_model_of(&self.image, NG_OBJECT_DRIVER_DEVICE))
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let mut schedule = NgSouthwardSchedule::default();
        let model = device.map_or_else(NgNativeObject::absent, NativeObject::borrow);
        // SAFETY: The same verified image, driver, optional device and exclusive output remain live.
        let status = unsafe { read(self.borrow(), generation, model, &mut schedule) };
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        let max_concurrency = usize::try_from(schedule.max_concurrency)
            .ok()
            .and_then(NonZeroUsize::new)
            .ok_or(FactoryError::InvalidOutput)?;
        if schedule.reserved != 0 {
            return Err(FactoryError::InvalidOutput);
        }
        let group = match schedule.group_present {
            0 if schedule.group == [0; 16] => None,
            1 if device.is_some() => Some(CollectionGroupKey(schedule.group)),
            _ => return Err(FactoryError::InvalidOutput),
        };
        Ok((CollectorConcurrencyProfile { max_concurrency }, group))
    }

    /// Query the active session's negotiated protocol capabilities fenced at `expected_generation`.
    pub fn southward_session_capabilities(
        &self,
        generation: u64,
        expected_generation: IngressGeneration,
    ) -> Result<Option<SessionCapabilities>, FactoryError> {
        let native = self
            .southward_lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let read = native
            .callbacks
            .southward_session_capabilities
            .ok_or(FactoryError::InvalidOutput)?;
        let mut raw = NgSessionCapabilities::default();
        // SAFETY: The verified image, driver instance, and exclusive output stay live through the call.
        let status = unsafe {
            read(
                self.borrow(),
                generation,
                expected_generation.into(),
                &mut raw,
            )
        };
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        if raw.reserved != [0; 5] {
            return Err(FactoryError::InvalidOutput);
        }
        match raw.known {
            0 => Ok(None),
            1 => {
                let version =
                    CapabilityVersion::from_raw(raw.version).ok_or(FactoryError::InvalidOutput)?;
                Ok(Some(SessionCapabilities {
                    version,
                    pdu_bytes: raw.pdu_bytes,
                    namespace_version: raw.namespace_version,
                    max_items_per_request: raw.max_items_per_request,
                    max_in_flight_requests: raw.max_in_flight_requests,
                }))
            }
            _ => Err(FactoryError::InvalidOutput),
        }
    }

    /// Borrow, validate and meter an outcome while the issuing image retains its original result.
    pub fn receive_collection(
        &self,
        context: &CollectionContext,
        pending: &PendingIngress,
    ) -> Result<ReceivedCollection, u32> {
        let visit = self.collection_visit.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: This object's issuing image and verified visit callback remain retained.
        unsafe { ReceivedCollection::read(self.borrow(), visit, &self.image, context, pending) }
    }

    /// Borrow exact same-image models to resolve the original driver's physical exclusion.
    pub fn resolve_control_binding(
        &self,
        request: &ControlRequest<'_>,
        authority: ControlAuthority,
        receiving: &DataLease,
    ) -> Result<BackingOwner<ControlBinding, ByteLease>, FactoryError> {
        let native = self
            .southward_lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let resolve = native
            .callbacks
            .control_binding
            .ok_or(FactoryError::InvalidOutput)?;
        if !request.belongs_to(&self.image) {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        // SAFETY: The verified callback and every same-image target stay live during resolution.
        unsafe { request.resolve(authority, receiving, &self.image, self.borrow(), resolve) }
    }
}

/// One original native group, reusable only with the exact host-validated point plan.
pub struct NativeCollectionPlan {
    handle: NonNull<c_void>,
    instance: Shared<NativeObject>,
    expected: Arc<CollectionPlan>,
}

// SAFETY: The issuing table retains one immutable reusable plan. It releases only with final ownership.
unsafe impl Send for NativeCollectionPlan {}
// SAFETY: Each shared borrow starts an independent operation using the immutable, retained group.
unsafe impl Sync for NativeCollectionPlan {}

/// Actual crossing of the preparation callback and its ordinal in a measured image.
#[derive(Clone, Copy, Default)]
pub struct CollectionPrepareCall {
    /// Whether execution reached the actual C callback.
    pub entered: bool,
    /// Entry order, including calls outside a marked phase while image observation is active.
    #[cfg(ng_measurement)]
    pub ordinal: Option<u64>,
}

impl CollectionPrepareCall {
    fn enter(&mut self) {
        #[cfg(ng_measurement)]
        static IMAGE_TRACE: OnceLock<bool> = OnceLock::new();
        #[cfg(ng_measurement)]
        static CALLBACKS: AtomicU64 = AtomicU64::new(0);
        self.entered = true;
        #[cfg(ng_measurement)]
        if *IMAGE_TRACE.get_or_init(|| env::var_os("NG_MEASURE_COLLECTION_IMAGE_TSV").is_some()) {
            self.ordinal = CALLBACKS
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                    previous.checked_add(1)
                })
                .ok()
                .map(|previous| previous + 1);
        }
    }
}

impl NativeCollectionPlan {
    /// Compile and admit one reusable native protocol collection plan bound to `cache_key`.
    pub fn prepare(
        instance: Shared<NativeObject>,
        generation: u64,
        ingress_generation: IngressGeneration,
        cache_key: CollectionPlanCacheKey,
        devices: &[SouthwardDeviceObjects],
        expected: Arc<CollectionPlan>,
        callback: &mut CollectionPrepareCall,
    ) -> Result<Shared<Self>, FactoryError> {
        let native = instance
            .southward_lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let callbacks = native
            .callbacks
            .collection
            .ok_or(FactoryError::InvalidOutput)?;
        if devices
            .iter()
            .any(|device| !device.belongs_to(&instance.image))
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let original = &native.original;
        let owner = PreparedShared::try_new(original).map_err(FactoryError::Io)?;
        let points = expected.points();
        let specs = Buffer::try_new(original, points.len(), |index| {
            let point = &points[index];
            NgCollectionPointSpec {
                device_id: point.device_id,
                point_id: point.point_id,
                point_key_id: NgPointKey {
                    slot: point.key.slot,
                    generation: point.key.generation,
                },
                kind: match point.kind {
                    DataPointType::Attribute => NG_SAMPLE_ATTRIBUTE_BATCH,
                    DataPointType::Telemetry => NG_SAMPLE_TELEMETRY_BATCH,
                },
                scope: point.scope as u8,
                reserved: [0; 3],
                key: NgByteSlice {
                    data: point.point_key.as_ptr(),
                    len: point.point_key.len() as u64,
                },
            }
        })
        .map_err(FactoryError::Io)?;
        let raw_cache_key = NgCollectionPlanCacheKey {
            activation_generation: cache_key.activation_generation.get(),
            session_generation: cache_key.session_generation.get(),
            capabilities: NgSessionCapabilities {
                version: cache_key.capabilities.version.get(),
                namespace_version: cache_key.capabilities.namespace_version,
                pdu_bytes: cache_key.capabilities.pdu_bytes,
                max_items_per_request: cache_key.capabilities.max_items_per_request,
                max_in_flight_requests: cache_key.capabilities.max_in_flight_requests,
                known: 1,
                reserved: [0; 5],
            },
            concurrency_profile: cache_key.concurrency_profile,
            reserved: [0; 6],
        };
        let mut raw = NgNativeObject::absent();
        let status = SouthwardDeviceObjects::with_table(devices, original, |devices| {
            {
                callback.enter();
            }
            // SAFETY: The original host keeps the issuing image, models and keys live through preparation.
            unsafe {
                (callbacks.prepare)(
                    instance.borrow(),
                    NgSouthwardCollectionPlan {
                        generation,
                        ingress_generation: ingress_generation.into(),
                        cache_key: raw_cache_key,
                        devices: devices.as_ptr(),
                        device_count: devices.len() as u64,
                        expected: specs.as_ptr(),
                        expected_count: specs.len() as u64,
                    },
                    &mut raw,
                )
            }
        })
        .map_err(FactoryError::Status)?;
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        let handle = NonNull::new(raw.handle).ok_or(FactoryError::InvalidOutput)?;
        if raw.kind != NG_OBJECT_COLLECTION_PLAN || raw.reserved != 0 {
            return Err(FactoryError::InvalidOutput);
        }
        owner
            .initialize(Self {
                handle,
                instance,
                expected,
            })
            .map_err(FactoryError::Io)
    }

    fn borrow(&self) -> NgNativeObject {
        NgNativeObject {
            handle: self.handle.as_ptr(),
            kind: NG_OBJECT_COLLECTION_PLAN,
            reserved: 0,
        }
    }
}

impl Drop for NativeCollectionPlan {
    fn drop(&mut self) {
        // SAFETY: This is the last host owner of that exact prepared group in its pinned image.
        let status = unsafe { (self.instance.release)(self.borrow()) };
        if status != NG_STATUS_OK {
            tracing::error!(status, "native collection plan release was refused");
        }
    }
}

impl Debug for NativeObject {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("NativeObject")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

// SAFETY: The creating ABI owns a Send and Sync object and the wrapper owns its release.
unsafe impl Send for NativeObject {}
// SAFETY: Sharing only permits immutable observation; the final owner alone releases.
unsafe impl Sync for NativeObject {}

impl Drop for NativeObject {
    fn drop(&mut self) {
        // SAFETY: Only this final owner returns the original tagged address to its image.
        let status = unsafe { (self.release)(self.borrow()) };
        #[cfg(ng_measurement)]
        if let Some(identity) = self.observed_collection {
            CollectionEvent::Release { status }.record(identity, Instant::now());
        }
        if status != NG_STATUS_OK {
            tracing::error!(status, "original image refused object release");
        }
    }
}

pub(crate) enum OperationInput {
    Commissioning {
        opcode: u32,
        revocations: Option<Shared<RevocationProvider>>,
        operand: Option<Shared<NativeObject>>,
        bytes: Bytes,
        deadline: Instant,
        receiving: HostBudgetProvider,
        max_response_bytes: usize,
    },
    Convert {
        bytes: Bytes,
    },
    ValidateTransition {
        previous: Shared<NativeObject>,
        candidate: Shared<NativeObject>,
    },
    CreateNorthward {
        identity: Bytes,
        configuration: Shared<NativeObject>,
        services: Shared<NorthwardServices>,
    },
    CreateSouthward {
        topology: Shared<SouthwardTopology>,
        services: Shared<SouthwardServices>,
        prepared: Option<Shared<NativeObject>>,
    },
    Material {
        channel: Shared<NativeObject>,
        request: MaterialRequest,
        services: InstalledMaterialServices,
    },
    Lifecycle {
        instance: Shared<NativeObject>,
        opcode: u32,
    },
    SouthwardLifecycle {
        instance: Shared<NativeObject>,
        opcode: u32,
    },
    Collect {
        plan: Shared<NativeCollectionPlan>,
        identity: CollectionIdentity,
        deadline: Instant,
    },
    Control {
        instance: Shared<NativeObject>,
        context: Shared<HostControlContext>,
        progress: ControlProgressProvider,
        receiving: HostBudgetProvider,
        limits: ControlCapacity,
    },
    Capability {
        instance: Shared<NativeObject>,
        bytes: Bytes,
        allocation: HostBudgetProvider,
        response: CapabilityResponseProvider,
    },
    Deliver {
        observer: Option<Recorder>,
        instance: Shared<NativeObject>,
        bytes: Bytes,
        id: Uuid,
        fencing: DeliveryFencing,
        deadline: Instant,
        max_payload_bytes: usize,
        receiving: DeliveryQuote,
    },
    WaitForDelivery {
        ticket: Shared<NativeObject>,
        id: Uuid,
    },
}

struct State {
    publication: Option<Shared<Reception>>,
    dispatching: bool,
    reference_count: u64,
    accepting_result: bool,
    result: Option<OperationOutcome>,
}

impl State {
    fn retire(&mut self) -> Option<Shared<Reception>> {
        if self.dispatching || self.reference_count != 0 {
            return None;
        }
        self.publication.take()
    }
}

struct Reception {
    key: NgOperationKey,
    original: ByteBudget,
    input: OperationInput,
    image: Arc<ResidentImage>,
    callbacks: OperationCallbacks,
    state: Mutex<State, Spinlock>,
    changed: WaitQueue<Spinlock>,
}

impl Reception {
    fn request(&self) -> NgOperationRequest {
        let owner = NgRetainedContext {
            context: ptr::from_ref(self).cast_mut().cast(),
            retain: Some(retain),
            release: Some(release),
        };
        let (operation, bytes, objects) = match &self.input {
            OperationInput::Commissioning {
                opcode,
                operand,
                bytes,
                ..
            } => (
                *opcode,
                NgByteSlice {
                    data: bytes.as_ptr(),
                    len: bytes.len() as u64,
                },
                [
                    operand
                        .as_ref()
                        .map_or_else(NgNativeObject::absent, |value| value.borrow()),
                    NgNativeObject::absent(),
                ],
            ),
            OperationInput::Convert { bytes } => (
                NG_FACTORY_CONVERT_CONFIG,
                NgByteSlice {
                    data: bytes.as_ptr(),
                    len: bytes.len() as u64,
                },
                [NgNativeObject::absent(); 2],
            ),
            OperationInput::ValidateTransition {
                previous,
                candidate,
            } => (
                NG_FACTORY_VALIDATE_TRANSITION,
                NgByteSlice::absent(),
                [previous.borrow(), candidate.borrow()],
            ),
            OperationInput::CreateNorthward {
                identity,
                configuration,
                ..
            } => (
                NG_FACTORY_CREATE_NORTHWARD,
                NgByteSlice {
                    data: identity.as_ptr(),
                    len: identity.len() as u64,
                },
                [configuration.borrow(), NgNativeObject::absent()],
            ),
            OperationInput::CreateSouthward {
                topology, prepared, ..
            } => (
                NG_FACTORY_CREATE_SOUTHWARD,
                NgByteSlice::absent(),
                [
                    topology.channel.borrow(),
                    prepared
                        .as_ref()
                        .map_or_else(NgNativeObject::absent, |material| material.borrow()),
                ],
            ),
            OperationInput::Material {
                channel, request, ..
            } => {
                let (opcode, operand) = match request {
                    MaterialRequest::Prepare { .. } => {
                        (NG_FACTORY_PREPARE_MATERIAL, NgNativeObject::absent())
                    }
                    MaterialRequest::Verify { material } => {
                        (NG_FACTORY_VERIFY_MATERIAL, material.borrow())
                    }
                };
                (opcode, NgByteSlice::absent(), [channel.borrow(), operand])
            }
            OperationInput::Lifecycle { opcode, .. }
            | OperationInput::SouthwardLifecycle { opcode, .. } => (
                *opcode,
                NgByteSlice::absent(),
                [NgNativeObject::absent(); 2],
            ),
            OperationInput::Collect { plan, .. } => (
                NG_SOUTHWARD_COLLECT,
                NgByteSlice::absent(),
                [plan.borrow(), NgNativeObject::absent()],
            ),
            OperationInput::Control { .. } => (
                NG_SOUTHWARD_EXECUTE_CONTROL,
                NgByteSlice::absent(),
                [NgNativeObject::absent(); 2],
            ),
            OperationInput::Capability { bytes, .. } => (
                NG_CAPABILITY_INVOKE,
                NgByteSlice {
                    data: bytes.as_ptr(),
                    len: bytes.len() as u64,
                },
                [NgNativeObject::absent(); 2],
            ),
            OperationInput::Deliver { bytes, .. } => (
                NG_NORTHWARD_SUBMIT_DELIVERY,
                NgByteSlice {
                    data: bytes.as_ptr(),
                    len: bytes.len() as u64,
                },
                [NgNativeObject::absent(); 2],
            ),
            OperationInput::WaitForDelivery { .. } => (
                NG_NORTHWARD_WAIT_DELIVERY,
                NgByteSlice::absent(),
                [NgNativeObject::absent(); 2],
            ),
        };
        NgOperationRequest {
            key: self.key,
            input: NgOperationInput {
                owner,
                bytes,
                objects,
            },
            receiver: NgOperationReceiver {
                owner,
                finish: Some(complete),
            },
            operation,
            reserved: 0,
        }
    }
}

/// One host-owned operation awaiting the original image's retained terminal receipt.
pub struct NativeOperation {
    handle: NonNull<c_void>,
    reception: Shared<Reception>,
    callbacks: OperationCallbacks,
}

// SAFETY: All original operations are thread-safe and the raw address is never dereferenced here.
unsafe impl Send for NativeOperation {}
// SAFETY: Concurrent shared borrows cannot retire the unique issued address.
unsafe impl Sync for NativeOperation {}

impl NativeOperation {
    /// Submit a real lifecycle call while retaining the original image and its app services.
    ///
    /// # Safety
    /// An app that starts this instance retains its original object through an accepted
    /// stop receipt. An unresolved stop keeps the object in the original lifecycle owner.
    pub unsafe fn northward_lifecycle(
        instance: Shared<NativeObject>,
        key: NgOperationKey,
        operation: LifecycleAction,
    ) -> Result<Self, FactoryError> {
        let lifecycle = instance
            .lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let image = Arc::clone(&instance.image);
        let original = lifecycle.original.clone();
        let callbacks = lifecycle.callbacks;
        let handle = instance.handle;
        let opcode = match operation {
            LifecycleAction::Start => NG_NORTHWARD_START,
            LifecycleAction::Stop => NG_NORTHWARD_STOP,
        };
        Self::start(
            image,
            callbacks,
            &original,
            handle,
            key,
            OperationInput::Lifecycle { instance, opcode },
        )
    }

    /// Submit a real driver start or join while retaining the original channel services.
    ///
    /// # Safety
    /// The channel owner retains this driver through a successful joined stop. An incomplete
    /// stop leaves the original channel and its live owner installed.
    pub unsafe fn southward_lifecycle(
        instance: Shared<NativeObject>,
        key: NgOperationKey,
        action: LifecycleAction,
    ) -> Result<Self, FactoryError> {
        let lifecycle = instance
            .southward_lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let original = lifecycle.original.clone();
        let opcode = match action {
            LifecycleAction::Start => NG_SOUTHWARD_START,
            LifecycleAction::Stop => NG_SOUTHWARD_STOP,
        };
        Self::start(
            Arc::clone(&instance.image),
            lifecycle.callbacks,
            &original,
            instance.handle,
            key,
            OperationInput::SouthwardLifecycle { instance, opcode },
        )
    }

    /// Dispatch only the group and absolute deadline of this exact current host attempt.
    pub fn collect_southward(
        plan: &Shared<NativeCollectionPlan>,
        key: NgOperationKey,
        context: &CollectionContext,
    ) -> Result<Self, FactoryError> {
        if !Arc::ptr_eq(context.plan(), &plan.expected) {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let instance = &plan.instance;
        let native = instance
            .southward_lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        if context.cancellation().is_cancelled() {
            return Err(FactoryError::Status(NG_STATUS_CANCELLED));
        }
        if Instant::now() >= context.deadline() {
            return Err(FactoryError::Status(NG_STATUS_EXPIRED));
        }
        Self::start(
            Arc::clone(&instance.image),
            native.callbacks,
            &native.original,
            instance.handle,
            key,
            OperationInput::Collect {
                plan: plan.clone(),
                identity: context.identity(),
                deadline: context.deadline(),
            },
        )
    }

    /// Execute under the registered host grant and await the original driver terminal.
    pub async fn execute_southward_control(
        instance: &Shared<NativeObject>,
        key: NgOperationKey,
        request: &ControlRequest<'_>,
        context: HostControlContext,
        limits: ControlCapacity,
    ) -> DriverResult<ControlOutcome> {
        context.remaining()?;
        if request.generation != key.generation || !request.belongs_to(&instance.image) {
            return Err(native_control_error(
                NG_STATUS_INVALID_BUFFER,
                None,
                context.receiving(),
            ));
        }
        let native = instance
            .southward_lifecycle
            .as_ref()
            .ok_or(DriverError::ServiceUnavailable)?;
        let start = native
            .callbacks
            .start_control
            .ok_or(DriverError::ServiceUnavailable)?;
        let original = context.receiving().budget().clone();
        let generation = NonZeroU64::new(context.target().generation.session_epoch)
            .ok_or(DriverError::ServiceUnavailable)?;
        let evidence = NonZeroU64::new(limits.max_event_bytes).ok_or(DriverError::DataAdmission)?;
        let runtime = Handle::try_current().map_err(|_| DriverError::ServiceUnavailable)?;
        let context =
            Shared::try_new(&original, || context).map_err(|_| DriverError::DataAdmission)?;
        let progress = ControlProgressProvider::new(runtime, context.clone(), generation, evidence)
            .map_err(|_| DriverError::DataAdmission)?;
        let receiving =
            HostBudgetProvider::new(&original).map_err(|_| DriverError::DataAdmission)?;
        let call = Self::dispatch(
            Arc::clone(&instance.image),
            native.callbacks,
            &original,
            key,
            OperationInput::Control {
                instance: instance.clone(),
                context: context.clone(),
                progress,
                receiving,
                limits,
            },
            |reception, operation, output| {
                let OperationInput::Control {
                    instance,
                    context,
                    progress,
                    receiving,
                    limits,
                } = &reception.input
                else {
                    return NG_STATUS_INVALID_BUFFER;
                };
                let deadline = context.deadline();
                request
                    .with_target(&original, |target| {
                        // SAFETY: The installing host retains the exact values, authority, deadline and exclusive output.
                        let status = unsafe {
                            start(
                                instance.borrow(),
                                NgSouthwardControlRequest {
                                    operation,
                                    target,
                                    origin: NgControlOrigin::borrow(context),
                                    binding: NgControlBindingView::borrow(
                                        &context.target().binding,
                                    ),
                                    receiving: receiving.callbacks(),
                                    deadline: NgDeadline::borrow(Some(&deadline)),
                                    progress: progress.callbacks(),
                                    max_footprints: limits.max_footprints as u64,
                                    max_binding_bytes: limits.max_binding_bytes,
                                    max_terminal_bytes: limits.max_event_bytes,
                                },
                                output,
                            )
                        };
                        if status == NG_STATUS_OK {
                            // The wire reply can precede the native confirmation owner's retirement.
                            receiving.retire_on_last_reference();
                        }
                        status
                    })
                    .unwrap_or_else(|error| match error {
                        FactoryError::Status(code) => code,
                        FactoryError::Io(_) => NG_STATUS_RESOURCE_LIMIT,
                        _ => NG_STATUS_INVALID_BUFFER,
                    })
            },
        )
        .map_err(|error| match error {
            FactoryError::Status(code) => native_control_error(code, None, context.receiving()),
            _ => DriverError::ServiceUnavailable,
        })?;
        let terminal = tokio::select! {
            biased;
            terminal = call.outcome() => terminal,
            _ = context.cancellation().cancelled() => {
                call.cancel(key).map_err(|_| DriverError::ServiceUnavailable)?;
                call.outcome().await
            }
        };
        if terminal.status != NG_STATUS_OK {
            return Err(native_control_error(
                terminal.status,
                terminal.detail.as_deref(),
                context.receiving(),
            ));
        }
        let body = terminal.detail.ok_or(DriverError::DataAdmission)?;
        let body = json_copy::parse_slice(context.receiving(), &body)
            .map_err(|error| match error {
                CopyError::Capacity => DriverError::DataAdmission,
                CopyError::Json(_) => {
                    DriverError::ExecutionError("Invalid native terminal control evidence".into())
                }
            })?
            .transfer(context.receiving())
            .map_err(|_| DriverError::DataAdmission)?;
        serde_json::from_value(body).map_err(|_| {
            DriverError::ExecutionError("Invalid native terminal control outcome".into())
        })
    }

    /// Invoke an installed observation using the caller's exact original admission control.
    pub async fn invoke_capability(
        instance: &Shared<NativeObject>,
        key: NgOperationKey,
        id: &str,
        bytes: Bytes,
        context: CapabilityContext,
    ) -> Result<CapabilityReply, FactoryError> {
        context
            .check()
            .map_err(|error| FactoryError::Status(capability_status(error)))?;
        let operations = instance
            .lifecycle
            .as_ref()
            .map(|native| native.callbacks)
            .or_else(|| {
                instance
                    .southward_lifecycle
                    .as_ref()
                    .map(|native| native.callbacks)
            })
            .ok_or(FactoryError::InvalidOutput)?;
        let callbacks = operations.capability;
        let original = native_budget(context.allocation_budget()).map_err(FactoryError::Io)?;
        let allocation = HostBudgetProvider::new(&original).map_err(FactoryError::Io)?;
        let response =
            CapabilityResponseProvider::new(context.clone()).map_err(FactoryError::Io)?;
        let deadline = context.deadline();
        let call = Self::dispatch(
            Arc::clone(&instance.image),
            operations,
            &original,
            key,
            OperationInput::Capability {
                instance: instance.clone(),
                bytes,
                allocation,
                response,
            },
            |reception, operation, output| {
                let OperationInput::Capability {
                    instance,
                    allocation,
                    response,
                    ..
                } = &reception.input
                else {
                    return NG_STATUS_INVALID_BUFFER;
                };
                // SAFETY: The verified image borrows the original scoped authority and retained inputs.
                unsafe {
                    (callbacks.invoke)(
                        instance.borrow(),
                        NgCapabilityInvokeRequest {
                            operation,
                            id: NgByteSlice {
                                data: id.as_ptr(),
                                len: id.len() as u64,
                            },
                            deadline: NgDeadline::borrow(Some(&deadline)),
                            allocation: allocation.callbacks(),
                            response: response.callbacks(),
                        },
                        output,
                    )
                }
            },
        )?;
        let outcome = tokio::select! {
            biased;
            _ = context.cancellation().cancelled() => return Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED)),
            _ = time::sleep_until(deadline.into()) => return Err(FactoryError::Status(NG_STATUS_EXPIRED)),
            result = call.outcome() => result,
        };
        if outcome.status != NG_STATUS_OK {
            return Err(FactoryError::Status(outcome.status));
        }
        let reply = outcome.object.ok_or(FactoryError::InvalidOutput)?;
        // SAFETY: The reply and byte reader belong to the exact verified image behind this operation.
        let body = unsafe { callbacks.retain_body(reply, context.response_limit()) }?;
        // SAFETY: The original receiving context granted this body and its lease through the same call.
        unsafe { context.accept_native_body(body) }
            .map_err(|error| FactoryError::Status(capability_status(error)))
    }

    /// Submit a delivery under the live application's original deadline and receiving budget.
    /// The original typed payload and wire representation determine the receiving quote.
    pub fn submit_northward_delivery(
        instance: Shared<NativeObject>,
        key: NgOperationKey,
        request: &DeliveryRequest,
        maximum_receiving_bytes: usize,
    ) -> Result<Self, FactoryError> {
        let lifecycle = instance
            .lifecycle
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        if Instant::now() >= request.deadline {
            return Err(FactoryError::Status(NG_STATUS_EXPIRED));
        }
        let view = request.data.view();
        let bytes =
            wire::bounded_northward_binary(&lifecycle.original, request.max_payload_bytes, view)
                .map_err(|error| match error.kind() {
                    StdErrorKind::FileTooLarge => {
                        FactoryError::Status(NG_STATUS_DELIVERY_UNSENT_TOO_LARGE)
                    }
                    StdErrorKind::InvalidData => FactoryError::Status(NG_STATUS_DELIVERY_PAYLOAD),
                    StdErrorKind::OutOfMemory => FactoryError::Status(NG_STATUS_RESOURCE_LIMIT),
                    _ => FactoryError::Io(error),
                })?;
        let receiving = DeliveryQuote::measure(&lifecycle.original, &bytes, view)
            .filter(|quote| quote.peak <= maximum_receiving_bytes.min(lifecycle.original.limit()))
            .ok_or(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))?;
        let original = lifecycle.original.clone();
        Self::start(
            Arc::clone(&instance.image),
            lifecycle.callbacks,
            &original,
            instance.handle,
            key,
            OperationInput::Deliver {
                observer: request.data.observer().cloned(),
                instance,
                bytes,
                id: request.delivery_id,
                fencing: request.fencing,
                deadline: request.deadline,
                max_payload_bytes: request.max_payload_bytes,
                receiving,
            },
        )
    }

    /// Wait on the original image's admitted ticket for the actual terminal result.
    pub fn wait_for_northward_delivery(
        ticket: Shared<NativeObject>,
        key: NgOperationKey,
    ) -> Result<Self, FactoryError> {
        let route = ticket
            .delivery
            .as_ref()
            .ok_or(FactoryError::InvalidOutput)?;
        let original = route.original.clone();
        let id = route.id;
        Self::start(
            Arc::clone(&ticket.image),
            route.callbacks,
            &original,
            ticket.handle,
            key,
            OperationInput::WaitForDelivery { ticket, id },
        )
    }

    pub(crate) fn start(
        image: Arc<ResidentImage>,
        callbacks: OperationCallbacks,
        original: &ByteBudget,
        factory: NonNull<c_void>,
        key: NgOperationKey,
        input: OperationInput,
    ) -> Result<Self, FactoryError> {
        Self::dispatch(
            image,
            callbacks,
            original,
            key,
            input,
            |reception, request, output| {
                match (&reception.input, callbacks.create_northward) {
                    (
                        OperationInput::Commissioning {
                            receiving,
                            revocations,
                            deadline,
                            max_response_bytes,
                            ..
                        },
                        _,
                    ) => {
                        let Some(api) = callbacks.commissioning else {
                            return NG_STATUS_INVALID_BUFFER;
                        };
                        let floor = revocations.as_ref().map(|provider| provider.comparison());
                        // SAFETY: The issuing factory, retained input and callbacks remain live
                        // until native completion. The deadline is read synchronously at admission.
                        let status = unsafe {
                            (api.start)(
                                factory.as_ptr(),
                                NgCommissioningRequest {
                                    operation: request,
                                    revocations: floor.as_ref().map_or(ptr::null(), ptr::from_ref),
                                    deadline: NgDeadline::borrow(Some(deadline)),
                                    receiving: receiving.callbacks(),
                                    max_response_bytes: *max_response_bytes as u64,
                                },
                                output,
                            )
                        };
                        if status == NG_STATUS_OK {
                            // A successful Open can retain this account for the lifetime of the
                            // bounded passive queue or protocol session. Retire on its final release.
                            receiving.retire_on_last_reference();
                        }
                        status
                    }
                    (OperationInput::CreateNorthward { services, .. }, Some(create)) => {
                        // SAFETY: Verified callbacks belong to the retained image, and the app service bundle
                        // remains live through the input and receiving lease.
                        unsafe {
                            create(
                                factory.as_ptr(),
                                NgNorthwardInstanceRequest {
                                    request,
                                    app_id: services.app_id,
                                    reserved: 0,
                                    extension: services.extension.callbacks(),
                                    metadata: services.metadata.callbacks(),
                                    changes: services.changes.callbacks(),
                                    observer: services.observer.callbacks(),
                                    ingress: services.ingress.callbacks(),
                                },
                                output,
                            )
                        }
                    }
                    (OperationInput::CreateNorthward { .. }, None) => NG_STATUS_INVALID_BUFFER,
                    (OperationInput::SouthwardLifecycle { instance, .. }, _) => {
                        match callbacks.run_southward {
                            Some(run) => {
                                // SAFETY: The same issuing driver and result context remain retained.
                                unsafe { run(instance.borrow(), request, output) }
                            }
                            None => NG_STATUS_INVALID_BUFFER,
                        }
                    }
                    (
                        OperationInput::Material {
                            request: material,
                            services,
                            ..
                        },
                        _,
                    ) => {
                        match callbacks.material {
                            Some(callbacks) => {
                                let (admission, admitted_bytes) = match material {
                                    MaterialRequest::Prepare {
                                        admitted_bytes,
                                        reservation,
                                    } => (reservation.callbacks(), *admitted_bytes as u64),
                                    MaterialRequest::Verify { .. } => (
                                        NgRetainedContext {
                                            context: ptr::null_mut(),
                                            retain: None,
                                            release: None,
                                        },
                                        0,
                                    ),
                                };
                                // SAFETY: The original factory, count and original material permits are retained.
                                unsafe {
                                    (callbacks.start)(
                                        factory.as_ptr(),
                                        NgSouthwardMaterialRequest {
                                            operation: request,
                                            deadline: NgDeadline::borrow(Some(&services.deadline)),
                                            revocations: services.revocations.comparison(),
                                            admission,
                                            admitted_bytes,
                                            engineering: services.engineering(),
                                        },
                                        output,
                                    )
                                }
                            }
                            None => NG_STATUS_INVALID_BUFFER,
                        }
                    }
                    (
                        OperationInput::CreateSouthward {
                            topology, services, ..
                        },
                        _,
                    ) => {
                        match callbacks.create_southward {
                            Some(create) => SouthwardDeviceObjects::with_table(
                                &topology.devices,
                                &reception.original,
                                |devices| {
                                    // SAFETY: The verified image, original models and complete installed bundle
                                    // remain owned by the host through the actual synchronous copy.
                                    unsafe {
                                        create(
                                            factory.as_ptr(),
                                            NgSouthwardInstanceRequest {
                                                request,
                                                devices: devices.as_ptr(),
                                                device_count: devices.len() as u64,
                                                pending_ingress: services
                                                    .pending_ingress
                                                    .callbacks(),
                                                revocations: services.revocations.callbacks(),
                                                ethernet: services.ethernet.callbacks(),
                                                generations: services.generations.callbacks(),
                                                samples: services.samples.callbacks(),
                                                work: services.samples.work_callbacks(),
                                                transport: services.transport.callbacks(),
                                                observer: services.observer.callbacks(),
                                            },
                                            output,
                                        )
                                    }
                                },
                            )
                            .unwrap_or_else(|code| code),
                            None => NG_STATUS_INVALID_BUFFER,
                        }
                    }
                    (
                        OperationInput::Collect {
                            plan,
                            identity,
                            deadline,
                        },
                        _,
                    ) => {
                        match callbacks.collection {
                            Some(collection) => {
                                #[cfg(ng_measurement)]
                                let started = collection_observation::start();
                                // SAFETY: The original instance, exact plan and deadline are retained through dispatch.
                                let status = unsafe {
                                    (collection.start)(
                                        plan.instance.borrow(),
                                        NgSouthwardCollectionRequest {
                                            operation: request,
                                            identity: NgCollectionIdentity {
                                                generation: identity.generation.into(),
                                                attempt: identity.attempt,
                                            },
                                            deadline: NgDeadline::borrow(Some(deadline)),
                                        },
                                        output,
                                    )
                                };
                                #[cfg(ng_measurement)]
                                if let Some(started) = started {
                                    let finished = Instant::now();
                                    CollectionEvent::Entry {
                                        ns: finished.duration_since(started).as_nanos(),
                                        status,
                                    }
                                    .record(*identity, finished);
                                }
                                status
                            }
                            None => NG_STATUS_INVALID_BUFFER,
                        }
                    }
                    (OperationInput::Lifecycle { instance, .. }, _)
                    | (
                        OperationInput::WaitForDelivery {
                            ticket: instance, ..
                        },
                        _,
                    ) => {
                        match callbacks.run_northward {
                            Some(run) => {
                                // SAFETY: The exact issuing image and object remain retained through dispatch.
                                unsafe {
                                    run(
                                        instance.borrow(),
                                        NgNorthwardOperationRequest {
                                            request,
                                            delivery_id: [0; 16],
                                            fencing: NgDeliveryFencing::default(),
                                            max_payload_bytes: 0,
                                            receiving_bytes: 0,
                                            retained_bytes: 0,
                                            payload_encoding: 0,
                                            reserved: 0,
                                            remaining_ns: None,
                                            record_output: instance
                                                .delivery
                                                .as_ref()
                                                .and_then(|route| route.observer.as_ref())
                                                .map(|_| record_delivery_output as _),
                                        },
                                        output,
                                    )
                                }
                            }
                            None => NG_STATUS_INVALID_BUFFER,
                        }
                    }
                    (
                        OperationInput::Deliver {
                            instance,
                            id,
                            fencing,
                            max_payload_bytes,
                            receiving,
                            observer,
                            ..
                        },
                        _,
                    ) => {
                        match callbacks.run_northward {
                            Some(run) => {
                                // SAFETY: The retained application input also owns the original deadline.
                                unsafe {
                                    run(
                                        instance.borrow(),
                                        NgNorthwardOperationRequest {
                                            request,
                                            delivery_id: *id.as_bytes(),
                                            fencing: NgDeliveryFencing {
                                                app_instance_id: fencing.app_instance_id,
                                                sink_session_generation: fencing
                                                    .sink_session_generation
                                                    .get(),
                                                route_generation: fencing.route_generation.get(),
                                                repair_generation: fencing.repair_generation.get(),
                                            },
                                            max_payload_bytes: *max_payload_bytes as u64,
                                            receiving_bytes: receiving.peak as u64,
                                            retained_bytes: receiving.retained as u64,
                                            payload_encoding:
                                                NG_NORTHWARD_ENCODING_CANONICAL_BINARY,
                                            reserved: 0,
                                            remaining_ns: Some(delivery_remaining_ns),
                                            record_output: observer
                                                .as_ref()
                                                .map(|_| record_delivery_output as _),
                                        },
                                        output,
                                    )
                                }
                            }
                            None => NG_STATUS_INVALID_BUFFER,
                        }
                    }
                    _ => match callbacks.start {
                        Some(start) => {
                            // SAFETY: The verified C function retains the original input and terminal receiver.
                            unsafe { start(factory.as_ptr(), request, output) }
                        }
                        None => NG_STATUS_INVALID_BUFFER,
                    },
                }
            },
        )
    }

    fn dispatch(
        image: Arc<ResidentImage>,
        callbacks: OperationCallbacks,
        original: &ByteBudget,
        key: NgOperationKey,
        input: OperationInput,
        begin: impl FnOnce(&Reception, NgOperationRequest, *mut NgOperationHandle) -> u32,
    ) -> Result<Self, FactoryError> {
        let reception = Shared::try_new(original, || Reception {
            key,
            original: original.clone(),
            input,
            image,
            callbacks,
            state: Mutex::new_with_raw_mutex(
                State {
                    publication: None,
                    dispatching: true,
                    reference_count: 0,
                    accepting_result: true,
                    result: None,
                },
                Spinlock::new(),
            ),
            changed: WaitQueue::new_with_raw_mutex(Spinlock::new()),
        })
        .map_err(|_| FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))?;
        reception.state.lock().publication = Some(reception.clone());
        let mut output = ptr::null_mut();
        // SAFETY: The verified image owns the factory and its callbacks. The
        // host shares its pinned input and receiver before the native retain.
        let request = reception.request();
        let status = catch_unwind(AssertUnwindSafe(|| begin(&reception, request, &mut output)))
            .unwrap_or(NG_STATUS_PLUGIN_FAILURE);
        {
            let mut state = reception.state.lock();
            state.dispatching = false;
            let publication = state.retire();
            drop(state);
            drop(publication);
        }
        let handle = match (status, NonNull::new(output)) {
            (NG_STATUS_OK, Some(handle)) => handle,
            (code, None) if code != NG_STATUS_OK => return Err(FactoryError::Status(code)),
            _ => return Err(FactoryError::InvalidOutput),
        };
        Ok(Self {
            handle,
            reception,
            callbacks,
        })
    }

    /// Signal only this exact operation generation; accepted work ends at its own terminal point.
    pub fn cancel(&self, key: NgOperationKey) -> Result<(), FactoryError> {
        // SAFETY: The originating image remains pinned and the operation remains borrowed.
        let status = unsafe { (self.callbacks.cancel)(self.handle.as_ptr(), key) };
        if status == NG_STATUS_OK {
            Ok(())
        } else {
            Err(FactoryError::Status(status))
        }
    }

    /// Await the first terminal outcome and the actual release of both callback references.
    pub async fn outcome(&self) -> OperationOutcome {
        loop {
            let changed = self.reception.changed.wait();
            let finished = {
                let state = self.reception.state.lock();
                (state.reference_count == 0)
                    .then(|| state.result.clone())
                    .flatten()
            };
            if let Some(outcome) = finished {
                return outcome;
            }
            let _ = changed.await;
        }
    }
}

impl Drop for NativeOperation {
    fn drop(&mut self) {
        let active = {
            let mut state = self.reception.state.lock();
            state.accepting_result = false;
            state.result.is_none()
        };
        if active {
            if let Err(error) = self.cancel(self.reception.key) {
                tracing::error!(%error, "native operation cancellation was refused");
            }
        }
        // SAFETY: This unique owner retires the address only in its issuing image.
        let status = unsafe { (self.callbacks.release)(self.handle.as_ptr()) };
        if status != NG_STATUS_OK {
            tracing::error!(status, "native operation release was refused");
        }
    }
}

unsafe extern "C" fn retain(context: *mut c_void) -> u32 {
    // SAFETY: The dispatcher publishes its original context before the callback is exposed.
    let Some(reception) = (unsafe { context.cast::<Reception>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let mut state = reception.state.lock();
    if !state.dispatching {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let Some(next) = state.reference_count.checked_add(1) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    state.reference_count = next;
    NG_STATUS_OK
}

unsafe extern "C" fn release(context: *mut c_void) -> u32 {
    // SAFETY: This paired release starts with one retained reference to the published context.
    let Some(reception) = (unsafe { context.cast::<Reception>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let mut state = reception.state.lock();
    if state.reference_count == 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    state.reference_count -= 1;
    let publication = state.retire();
    drop(state);
    // Active dispatch has no outcome waiter. Otherwise the detached owner keeps the context live.
    if let Some(publication) = publication {
        let _ = catch_unwind(AssertUnwindSafe(|| publication.changed.wake_all()));
    }
    NG_STATUS_OK
}

unsafe extern "C" fn complete(
    context: *mut c_void,
    key: NgOperationKey,
    outcome: NgOperationOutcome,
) -> u32 {
    // SAFETY: The terminal worker holds one reference to the original host publication.
    let Some(reception) = (unsafe { context.cast::<Reception>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut state = reception.state.lock();
        if key != reception.key || !state.accepting_result || state.result.is_some() {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        // SAFETY: The original sender holds both offers through this exclusive receipt.
        match unsafe { receive(reception, outcome) } {
            Ok(result) => {
                state.result = Some(result);
                NG_STATUS_OK
            }
            Err(code) => {
                state.result = Some(OperationOutcome {
                    status: code,
                    detail: None,
                    detail_admission_failed: false,
                    object: None,
                    confirmation: None,
                    driver_identity: None,
                });
                code
            }
        }
    }));
    let code = result.unwrap_or(NG_STATUS_PLUGIN_FAILURE);
    // Once a result owns the object, an observer wakeup cannot reverse the acknowledgement.
    if code != NG_STATUS_RESOURCE_RETIRED {
        let _ = catch_unwind(AssertUnwindSafe(|| reception.changed.wake_all()));
    }
    code
}

fn native_control_error(status: u32, detail: Option<&[u8]>, receiving: &DataLease) -> DriverError {
    let detail = detail
        .and_then(|bytes| str::from_utf8(bytes).ok())
        .unwrap_or("Native control operation refused");
    match status {
        NG_STATUS_EXPIRED => DriverError::Timeout(Duration::ZERO),
        NG_STATUS_RESOURCE_LIMIT => DriverError::DataAdmission,
        NG_STATUS_CONTROL_AUTHORITY_REVOKED => DriverError::ControlAuthorityRevoked,
        NG_STATUS_RESOURCE_RETIRED => DriverError::ServiceUnavailable,
        NG_STATUS_CONFIGURATION | NG_STATUS_INVALID_BUFFER => receiving
            .format(format_args!("{detail}"))
            .map(DriverError::ValidationError)
            .unwrap_or(DriverError::DataAdmission),
        NG_STATUS_CANCELLED | NG_STATUS_CONTROL_STATE => receiving
            .format(format_args!("{detail}"))
            .map(DriverError::InvalidStateError)
            .unwrap_or(DriverError::DataAdmission),
        _ => receiving
            .budget()
            .format(format_args!("{detail}"))
            .map(DriverError::received_execution)
            .unwrap_or(DriverError::DataAdmission),
    }
}

/// The ticket, the waiting operation and the output bytes must all belong to this
/// delivery. An output failure never asks the plugin to replay an acknowledged effect.
unsafe extern "C" fn record_delivery_output(context: *mut c_void, raw: NgByteSlice) -> u32 {
    // SAFETY: Wait retains the original Reception pointer until its last callback returns.
    let Some(reception) = (unsafe { context.cast::<Reception>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let OperationInput::WaitForDelivery { ticket, id } = &reception.input else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Some(observer) = ticket
        .delivery
        .as_ref()
        .filter(|route| route.id == *id)
        .and_then(|route| route.observer.as_ref())
    else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if raw.len == 0 || raw.len > MAX_FRAME as u64 || raw.data.is_null() {
        observer.mark_gap();
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The native callback borrows this exact initialized extent, bounded above by MAX_FRAME.
    let bytes = unsafe { slice::from_raw_parts(raw.data, raw.len as usize) };
    match catch_unwind(AssertUnwindSafe(|| observer.offer(bytes))) {
        Ok(true) => NG_STATUS_OK,
        Ok(false) => NG_STATUS_RESOURCE_LIMIT,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

unsafe extern "C" fn delivery_remaining_ns(context: *mut c_void, output: *mut u64) -> u32 {
    // SAFETY: The callback caller retains its exact published input through this call.
    let Some(reception) = (unsafe { context.cast::<Reception>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    let OperationInput::Deliver { deadline, .. } = &reception.input else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return NG_STATUS_EXPIRED;
    };
    let Ok(nanoseconds) = u64::try_from(remaining.as_nanos()) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The requesting image exclusively lends this result location.
    unsafe { output.write(nanoseconds) };
    NG_STATUS_OK
}

/// # Safety
/// The sender keeps immutable detail bytes and its offered object live until acknowledgement.
unsafe fn receive(
    reception: &Reception,
    outcome: NgOperationOutcome,
) -> Result<OperationOutcome, u32> {
    let length = usize::try_from(outcome.bytes.len).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if outcome.reserved != 0
        || outcome.object.reserved != 0
        || length > isize::MAX as usize
        || length > reception.original.limit()
        || (length != 0 && outcome.bytes.data.is_null())
    {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    let object = NonNull::new(outcome.object.handle);
    let empty_bytes = length == 0 && outcome.bytes.data.is_null();
    let mut confirmation = None;
    let expected = match (
        &reception.input,
        outcome.status,
        outcome.object.kind,
        object,
    ) {
        (OperationInput::Convert { .. }, NG_STATUS_OK, NG_OBJECT_PLUGIN_CONFIG, Some(handle))
            if empty_bytes =>
        {
            Some(handle)
        }
        (
            OperationInput::Commissioning {
                opcode: NG_FACTORY_COMMISSIONING_SESSION,
                ..
            },
            NG_STATUS_OK,
            NG_OBJECT_COMMISSIONING_SESSION,
            Some(handle),
        ) if empty_bytes => Some(handle),
        (
            OperationInput::Commissioning {
                opcode: NG_FACTORY_COMMISSIONING_COMMAND,
                max_response_bytes,
                ..
            },
            NG_STATUS_OK,
            NG_OBJECT_NONE,
            None,
        ) if length > 0 && length <= *max_response_bytes => None,
        (OperationInput::Commissioning { .. }, code, NG_OBJECT_NONE, None)
            if code != NG_STATUS_OK && length > 1024 =>
        {
            return Err(NG_STATUS_INVALID_BUFFER)
        }
        (OperationInput::ValidateTransition { .. }, NG_STATUS_OK, NG_OBJECT_NONE, None) => None,
        (
            OperationInput::Lifecycle { .. } | OperationInput::SouthwardLifecycle { .. },
            NG_STATUS_OK,
            NG_OBJECT_NONE,
            None,
        ) if empty_bytes => None,
        (
            OperationInput::CreateNorthward { .. },
            NG_STATUS_OK,
            NG_OBJECT_NORTHWARD_INSTANCE,
            Some(handle),
        ) => Some(handle),
        (
            OperationInput::CreateSouthward { .. },
            NG_STATUS_OK,
            NG_OBJECT_SOUTHWARD_INSTANCE,
            Some(handle),
        ) if empty_bytes => Some(handle),
        (
            OperationInput::Material {
                request: MaterialRequest::Prepare { .. },
                ..
            },
            NG_STATUS_OK,
            NG_OBJECT_PREPARED_MATERIAL,
            Some(handle),
        ) if empty_bytes => Some(handle),
        (
            OperationInput::Material {
                request: MaterialRequest::Verify { .. },
                ..
            },
            NG_STATUS_OK,
            NG_OBJECT_NONE,
            None,
        ) if empty_bytes => None,
        (
            OperationInput::Collect { .. },
            NG_STATUS_OK,
            NG_OBJECT_COLLECTION_OUTCOME,
            Some(handle),
        ) if empty_bytes => Some(handle),
        (OperationInput::Control { limits, .. }, NG_STATUS_OK, NG_OBJECT_NONE, None)
            if length != 0 && outcome.bytes.len <= limits.max_event_bytes =>
        {
            None
        }
        (
            OperationInput::Capability { .. },
            NG_STATUS_OK,
            NG_OBJECT_CAPABILITY_REPLY,
            Some(handle),
        ) if empty_bytes => Some(handle),
        (OperationInput::Deliver { .. }, NG_STATUS_OK, NG_OBJECT_DELIVERY_TICKET, Some(handle))
            if empty_bytes =>
        {
            Some(handle)
        }
        (OperationInput::WaitForDelivery { id, .. }, NG_STATUS_OK, NG_OBJECT_NONE, None)
            if length == NG_DELIVERY_RECEIPT_SIZE =>
        {
            // SAFETY: The original sender keeps this exact fixed receipt live through acceptance.
            let bytes = unsafe { slice::from_raw_parts(outcome.bytes.data, length) };
            let payload =
                NgDeliveryReceipt::try_from(bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
            if payload.delivery_id != *id.as_bytes() {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            let boundary = match payload.confirmation {
                NG_DELIVERY_TRANSPORT_FLUSHED => DeliveryConfirmation::TransportFlushed,
                NG_DELIVERY_BROKER_ACKNOWLEDGED => DeliveryConfirmation::BrokerAcknowledged,
                NG_DELIVERY_APPLIED_LOCALLY => DeliveryConfirmation::AppliedLocally,
                NG_DELIVERY_NOT_APPLICABLE => DeliveryConfirmation::NotApplicable,
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            };
            confirmation = Some(DeliveryReceipt {
                delivery_id: *id,
                confirmation: boundary,
            });
            None
        }
        (_, code, NG_OBJECT_NONE, None) if code != NG_STATUS_OK => None,
        _ => return Err(NG_STATUS_INVALID_BUFFER),
    };
    let has_diagnostic = length != 0 && confirmation.is_none();
    let detail = if !has_diagnostic {
        None
    } else {
        // SAFETY: The sender retains the original backing through this callback.
        let data = unsafe { slice::from_raw_parts(outcome.bytes.data, length) };
        Shared::try_from_slice(&reception.original, data).ok()
    };
    if has_diagnostic
        && detail.is_none()
        && matches!(reception.input, OperationInput::Commissioning { .. })
    {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    let object = expected
        .map(|handle| {
            // The constructor is called only after the host control is physically admitted.
            Shared::try_new(&reception.original, || NativeObject {
                handle,
                kind: outcome.object.kind,
                release: reception.callbacks.release_object,
                image: Arc::clone(&reception.image),
                lifecycle: match &reception.input {
                    OperationInput::CreateNorthward { services, .. } => Some(InstanceLifecycle {
                        original: reception.original.clone(),
                        callbacks: reception.callbacks,
                        _services: services.clone(),
                    }),
                    _ => None,
                },
                delivery: match &reception.input {
                    OperationInput::Deliver { id, observer, .. } => Some(TicketRoute {
                        id: *id,
                        observer: observer.clone(),
                        original: reception.original.clone(),
                        callbacks: reception.callbacks,
                    }),
                    _ => None,
                },
                southward_lifecycle: match &reception.input {
                    OperationInput::CreateSouthward {
                        services, topology, ..
                    } => Some(SouthwardLifecycle {
                        original: reception.original.clone(),
                        callbacks: reception.callbacks,
                        _services: services.clone(),
                        _topology: topology.clone(),
                    }),
                    _ => None,
                },
                collection_visit: match &reception.input {
                    OperationInput::Collect { .. } => {
                        reception.callbacks.collection.map(|call| call.visit)
                    }
                    _ => None,
                },
                #[cfg(ng_measurement)]
                observed_collection: match &reception.input {
                    OperationInput::Collect { identity, .. } => Some(*identity),
                    _ => None,
                },
                material_bytes: match &reception.input {
                    OperationInput::Material {
                        request: MaterialRequest::Prepare { .. },
                        ..
                    } => reception
                        .callbacks
                        .material
                        .map(|callbacks| callbacks.retained),
                    _ => None,
                },
            })
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)
        })
        .transpose()?;
    Ok(OperationOutcome {
        status: outcome.status,
        detail_admission_failed: detail.is_none() && has_diagnostic,
        detail,
        object,
        confirmation,
        driver_identity: None,
    })
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod reception_cases {
    use super::{FactoryError, NativeOperation, OperationCallbacks, OperationInput, ResidentImage};
    use crate::{
        capability_invoke::CapabilityCallbacks, plugin_identity::resident::NativeImageRegistry,
    };
    use bytes::Bytes;
    use ng_gateway_domain::{
        domain::native_artifact::NativeImageLimits, lifecycle::installation::RuntimePaths,
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{
        ffi::abi::{
            NgByteSlice, NgCapabilityInvokeRequest, NgNativeObject, NgOperationHandle,
            NgOperationKey, NgOperationOutcome, NgOperationReceiver, NgRetainedContext,
            NG_PLUGIN_SOUTHWARD, NG_STATUS_CANCELLED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION},
    };
    use ng_gateway_test_support::{identity::IdentityFixture, native_budget};
    use std::{
        env,
        error::Error,
        future::Future,
        ptr,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Barrier,
        },
        task::{Context, Wake, Waker},
        thread,
        time::Duration,
    };
    use tokio::{process::Command, time};

    /// Give the original image policy one independent process per test case.
    async fn run_in_fresh_process(name: &str) -> Result<bool, Box<dyn Error>> {
        const CASE_ENV: &str = "NG_TEST_NATIVE_RECEPTION_CASE";
        let selector = format!("operation::reception_cases::{name}");
        if env::var(CASE_ENV).ok().as_deref() == Some(selector.as_str()) {
            return Ok(false);
        }
        let temporary = tempfile::tempdir()?;
        let mut child = Command::new(env::current_exe()?);
        child
            .args([
                selector.as_str(),
                "--exact",
                "--test-threads=1",
                "--format=pretty",
            ])
            .env(CASE_ENV, &selector)
            .env("TMPDIR", temporary.path())
            .env("TMP", temporary.path())
            .env("TEMP", temporary.path())
            .kill_on_drop(true);
        let output = time::timeout(Duration::from_secs(30), child.output()).await??;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let passed = format!("test {selector} ... ok");
        if !output.status.success()
            || stdout
                .lines()
                .filter(|line| *line == "running 1 test")
                .count()
                != 1
            || stdout.lines().filter(|line| *line == passed).count() != 1
        {
            return Err(format!(
                "Isolated native test {selector} did not run successfully: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(true)
    }

    /// Count the host outcome notification delivered to the registered waiter.
    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct Calls {
        cancelled: AtomicUsize,
        released: AtomicUsize,
    }

    struct IssuedOperation {
        key: NgOperationKey,
        calls: Arc<Calls>,
    }

    extern "C" fn cancel_fixture(handle: NgOperationHandle, key: NgOperationKey) -> u32 {
        // SAFETY: Dispatch issued this exact boxed state and cancel borrows it before unique release.
        let Some(state) = (unsafe { handle.cast::<IssuedOperation>().as_ref() }) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        if state.key != key {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        state.calls.cancelled.fetch_add(1, Ordering::SeqCst);
        NG_STATUS_OK
    }

    extern "C" fn release_fixture(handle: NgOperationHandle) -> u32 {
        if handle.is_null() {
            return NG_STATUS_INVALID_BUFFER;
        }
        // SAFETY: The fixture dispatch transferred this exact Box and the host releases it once.
        let state = unsafe { Box::from_raw(handle.cast::<IssuedOperation>()) };
        state.calls.released.fetch_add(1, Ordering::SeqCst);
        NG_STATUS_OK
    }

    extern "C" fn no_object(_: NgNativeObject) -> u32 {
        NG_STATUS_INVALID_BUFFER
    }

    extern "C" fn no_invoke(
        _: NgNativeObject,
        _: NgCapabilityInvokeRequest,
        _: *mut NgOperationHandle,
    ) -> u32 {
        NG_STATUS_INVALID_BUFFER
    }

    extern "C" fn no_body(_: NgNativeObject, _: *mut NgByteSlice) -> u32 {
        NG_STATUS_INVALID_BUFFER
    }

    fn fixture_callbacks() -> OperationCallbacks {
        OperationCallbacks {
            start: None,
            cancel: cancel_fixture,
            release: release_fixture,
            release_object: no_object,
            create_northward: None,
            create_southward: None,
            run_southward: None,
            southward_schedule: None,
            southward_session_capabilities: None,
            collection: None,
            control_binding: None,
            start_control: None,
            capability: CapabilityCallbacks {
                invoke: no_invoke,
                body: no_body,
            },
            material: None,
            commissioning: None,
            run_northward: None,
        }
    }

    struct HostReference(NgRetainedContext);

    impl HostReference {
        /// Retain a valid context while the producer is still inside dispatch.
        fn retain(owner: NgRetainedContext) -> Result<Self, u32> {
            let retain = owner.retain.ok_or(NG_STATUS_INVALID_BUFFER)?;
            // SAFETY: The operation request lent this currently published original host context.
            let status = unsafe { retain(owner.context) };
            if status == NG_STATUS_OK {
                Ok(Self(owner))
            } else {
                Err(status)
            }
        }

        /// Complete an ordinary cancellation while this original receipt reference is live.
        fn cancelled(&self, receiver: &NgOperationReceiver, key: NgOperationKey) -> u32 {
            if self.0.context != receiver.owner.context {
                return NG_STATUS_INVALID_BUFFER;
            }
            let Some(finish) = receiver.finish else {
                return NG_STATUS_INVALID_BUFFER;
            };
            let result = NgOperationOutcome {
                status: NG_STATUS_CANCELLED,
                reserved: 0,
                bytes: NgByteSlice {
                    data: ptr::null(),
                    len: 0,
                },
                object: NgNativeObject::absent(),
            };
            // SAFETY: This guard still owns one original reference. The callback borrows an empty result.
            unsafe { finish(self.0.context, key, result) }
        }
    }

    impl Drop for HostReference {
        fn drop(&mut self) {
            if let Some(release) = self.0.release {
                // SAFETY: This unique guard retires the context reference acquired from the host.
                let status = unsafe { release(self.0.context) };
                assert_eq!(status, NG_STATUS_OK);
            }
        }
    }

    async fn actual_image() -> Result<Arc<ResidentImage>, Box<dyn Error>> {
        let fixture = IdentityFixture::compile(
            NG_PLUGIN_SOUTHWARD,
            false,
            SDK_BOOT_CONTRACT,
            SDK_VERSION,
            Some(SDK_BUILD_ID),
            None,
        )?;
        let registry = NativeImageRegistry::process(
            NativeImageLimits {
                max_images: 1,
                max_total_bytes: 16 * 1024 * 1024,
                max_image_bytes: 16 * 1024 * 1024,
                max_concurrent_loads: 1,
            },
            &ng_gateway_runtime::execution::ProcessMemory::from(native_budget::original()),
            Default::default(),
            &RuntimePaths::capture(".").expect("absolute test installation root"),
        )?;
        Ok(registry.with_image(fixture.path(), None, Ok).await?)
    }

    struct PendingFixture {
        operation: NativeOperation,
        calls: Arc<Calls>,
        owner: HostReference,
        receiver: HostReference,
        callback: NgOperationReceiver,
    }

    impl PendingFixture {
        /// Dispatch a valid host operation and retain the producer's two original references.
        fn start(
            image: Arc<ResidentImage>,
            original: &ByteBudget,
            key: NgOperationKey,
        ) -> Result<Self, Box<dyn Error>> {
            let calls = Arc::new(Calls::default());
            let mut retained = None;
            let operation = NativeOperation::dispatch(
                image,
                fixture_callbacks(),
                original,
                key,
                OperationInput::Convert {
                    bytes: Bytes::new(),
                },
                |_, request, output| {
                    let owner = match HostReference::retain(request.input.owner) {
                        Ok(value) => value,
                        Err(status) => return status,
                    };
                    let receiver = match HostReference::retain(request.receiver.owner) {
                        Ok(value) => value,
                        Err(status) => return status,
                    };
                    retained = Some((owner, receiver, request.receiver));
                    let handle = Box::new(IssuedOperation {
                        key,
                        calls: Arc::clone(&calls),
                    });
                    // SAFETY: Dispatch lends this real output location and accepts unique operation ownership.
                    unsafe { output.write(Box::into_raw(handle).cast()) };
                    NG_STATUS_OK
                },
            )?;
            let (owner, receiver, callback) =
                retained.ok_or("accepted operation lost its original references")?;
            Ok(Self {
                operation,
                calls,
                owner,
                receiver,
                callback,
            })
        }
    }

    #[tokio::test]
    async fn reception_requires_both_releases() -> Result<(), Box<dyn Error>> {
        if run_in_fresh_process("reception_requires_both_releases").await? {
            return Ok(());
        }
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let key = NgOperationKey {
            id: 7,
            generation: 5,
        };
        let stale = NgOperationKey {
            generation: 4,
            ..key
        };
        let PendingFixture {
            operation,
            calls,
            owner,
            receiver,
            callback,
        } = PendingFixture::start(actual_image().await?, &original, key)?;
        let operation = Arc::new(operation);
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let moved = Arc::clone(&operation);
            let peer = &barrier;
            scope.spawn(move || {
                peer.wait();
                assert!(matches!(
                    moved.cancel(stale),
                    Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
                ));
            });
            barrier.wait();
            assert!(matches!(
                operation.cancel(stale),
                Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
            ));
        });
        assert_eq!(
            receiver.cancelled(&callback, stale),
            NG_STATUS_RESOURCE_RETIRED
        );
        assert_eq!(receiver.cancelled(&callback, key), NG_STATUS_OK);
        assert_eq!(
            receiver.cancelled(&callback, key),
            NG_STATUS_RESOURCE_RETIRED
        );
        assert!(matches!(
            HostReference::retain(callback.owner),
            Err(NG_STATUS_RESOURCE_RETIRED)
        ));
        let mut outcome = Box::pin(operation.outcome());
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        assert!(outcome.as_mut().poll(&mut task).is_pending());
        drop(owner);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
        assert!(outcome.as_mut().poll(&mut task).is_pending());
        assert!(original.used_bytes() > baseline);
        drop(receiver);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        let done = time::timeout(Duration::from_secs(1), &mut outcome).await?;
        assert_eq!(done.status, NG_STATUS_CANCELLED);
        assert!(done.object.is_none());
        drop(outcome);
        drop(operation);
        assert_eq!(calls.cancelled.load(Ordering::SeqCst), 0);
        assert_eq!(calls.released.load(Ordering::SeqCst), 1);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn drop_fences_retained_completion() -> Result<(), Box<dyn Error>> {
        if run_in_fresh_process("drop_fences_retained_completion").await? {
            return Ok(());
        }
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let key = NgOperationKey {
            id: 9,
            generation: 3,
        };
        let PendingFixture {
            operation,
            calls,
            owner,
            receiver,
            callback,
        } = PendingFixture::start(actual_image().await?, &original, key)?;
        thread::scope(|scope| {
            scope.spawn(move || drop(operation));
        });
        assert_eq!(calls.cancelled.load(Ordering::SeqCst), 1);
        assert_eq!(calls.released.load(Ordering::SeqCst), 1);
        assert!(original.used_bytes() > baseline);
        assert_eq!(
            receiver.cancelled(&callback, key),
            NG_STATUS_RESOURCE_RETIRED
        );
        drop(owner);
        assert!(original.used_bytes() > baseline);
        drop(receiver);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn refused_dispatch_returns_reference() -> Result<(), Box<dyn Error>> {
        if run_in_fresh_process("refused_dispatch_returns_reference").await? {
            return Ok(());
        }
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let key = NgOperationKey {
            id: 11,
            generation: 2,
        };
        let mut acquired = false;
        let refused = NativeOperation::dispatch(
            actual_image().await?,
            fixture_callbacks(),
            &original,
            key,
            OperationInput::Convert {
                bytes: Bytes::new(),
            },
            |_, request, _| {
                let owner = match HostReference::retain(request.input.owner) {
                    Ok(value) => value,
                    Err(status) => return status,
                };
                acquired = true;
                // The producer withdraws admission before issuing an operation handle.
                drop(owner);
                NG_STATUS_RESOURCE_LIMIT
            },
        );
        assert!(acquired, "the original input reference was never acquired");
        assert!(matches!(
            refused,
            Err(FactoryError::Status(NG_STATUS_RESOURCE_LIMIT))
        ));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
