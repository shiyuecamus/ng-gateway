//! Create the native plugin with the original application's installed services.

use super::{
    abi::{
        NgFactoryHandle, NgNativeObject, NgNorthwardInstanceRequest, NgNorthwardOperationRequest,
        NgOperationHandle, NG_FACTORY_CREATE_NORTHWARD, NG_NORTHWARD_START, NG_NORTHWARD_STOP,
        NG_NORTHWARD_SUBMIT_DELIVERY, NG_NORTHWARD_WAIT_DELIVERY, NG_OBJECT_NORTHWARD_INSTANCE,
        NG_STATUS_CONFIGURATION, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SHUTDOWN_INCOMPLETE,
    },
    extension::NativeExtensionStore,
    factory::{northward_error, Factory},
    ingress::NativeNorthwardIngress,
    lifecycle::{NativeLifecycle, TransitionError},
    northward_delivery,
    northward_runtime::NativeRuntimeApi,
    object::{self, OfferedObject},
    observer::{NativeObserver, NativeObserverFactory},
    operation::{self, AcknowledgementMode, Reply},
    owned,
    runtime::LibraryBinding,
};
use crate::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{PreparedShared, Shared},
    capability::Definition,
    error::{NorthwardError, NorthwardResult},
    ffi::owned::Prepared,
    northward::{event_ingress::NorthwardEventSender, NorthwardInitContext, Plugin, PluginFactory},
    retry::RetryPolicy,
};

use serde::{Deserialize, Serialize};
use std::{
    alloc::Layout,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
};

/// The host's existing immutable application name and retry policy.
#[derive(Serialize, Deserialize)]
pub struct NorthwardIdentity<Name = String> {
    pub app_name: Name,
    pub retry_policy: RetryPolicy,
}

/// One plugin and the original receipt for its installed services.
pub(super) struct Instance {
    pub(super) plugin: Shared<dyn Plugin>,
    pub(super) binding: LibraryBinding,
    pub(super) lifecycle: NativeLifecycle,
    pub(super) generation: u64,
    pub(super) capabilities: &'static [Definition],
    _services: Shared<DataLease>,
}

impl Instance {
    async fn start(&self) -> Reply {
        match self.lifecycle.start(|| self.plugin.start()).await {
            Ok(()) => Reply::status(NG_STATUS_OK),
            Err(TransitionError::Refused(code)) => Reply::status(code),
            Err(TransitionError::Original(error)) => northward_error(error, self.binding.budget()),
        }
    }

    async fn stop(&self) -> Reply {
        match self.lifecycle.stop(|| self.plugin.stop()).await {
            Ok(()) => Reply::status(NG_STATUS_OK),
            Err(TransitionError::Refused(code)) => Reply::status(code),
            Err(TransitionError::Original(error)) => Reply::diagnostic(
                NG_STATUS_SHUTDOWN_INCOMPLETE,
                self.binding.budget(),
                format_args!("{error}"),
            ),
        }
    }
}

struct Services {
    extension: Arc<NativeExtensionStore>,
    metadata: Arc<NativeRuntimeApi>,
    observer: Arc<NativeObserverFactory>,
    ingress: NorthwardEventSender,
    credit: Shared<DataLease>,
}

impl Services {
    /// # Safety
    /// The trusted host keeps every original service context published through retain.
    unsafe fn retain(
        request: &NgNorthwardInstanceRequest,
        original: &ByteBudget,
    ) -> NorthwardResult<Self> {
        let credit = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| NorthwardError::out_of_memory())?;
        for size in [
            Layout::new::<NativeExtensionStore>(),
            Layout::new::<NativeRuntimeApi>(),
            Layout::new::<NativeObserver>(),
            Layout::new::<NativeObserverFactory>(),
        ] {
            let (layout, _) = Layout::new::<[usize; 2]>()
                .extend(size)
                .map_err(|_| NorthwardError::out_of_memory())?;
            credit
                .grow(layout.pad_to_align().size())
                .map_err(|_| NorthwardError::out_of_memory())?;
        }

        // SAFETY: Each retained context is part of the same installing application's service bundle.
        let extension = unsafe { NativeExtensionStore::from_abi(request.extension, original) }?;
        let metadata =
            // SAFETY: The metadata and change callbacks belong to the still-live installation request.
            unsafe { NativeRuntimeApi::from_abi(request.metadata, request.changes, original) }?;
        let observer =
            // SAFETY: The installing host retains the observer context until the adapter acquires its own reference.
            unsafe { NativeObserver::from_abi(request.observer, original) }.map_err(|code| {
                NorthwardError::RuntimeError {
                    reason: format!("native observer installation returned status {code}"),
                }
            })?;
        // SAFETY: The installing host keeps the ingress owner and callbacks live during the handoff.
        let ingress = unsafe { NativeNorthwardIngress::from_abi(request.ingress, original) }?;
        let ingress =
            Shared::try_new(original, || ingress).map_err(|_| NorthwardError::out_of_memory())?;
        Ok(Self {
            extension: Arc::new(extension),
            metadata: Arc::new(metadata),
            observer: Arc::new(NativeObserverFactory::from(observer)),
            ingress: NorthwardEventSender::Native(ingress),
            credit,
        })
    }
}

/// Create the real unstarted plugin inside its original SDK image.
///
/// # Safety
/// The factory, configuration, service contexts and exclusive result were furnished by
/// the exact negotiated host/image and remain live through synchronous dispatch.
pub unsafe extern "C" fn create(
    handle: NgFactoryHandle,
    request: NgNorthwardInstanceRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This dispatch owns the result slot until return.
    unsafe { output.write(ptr::null_mut()) };
    if request.app_id <= 0
        || request.reserved != 0
        || request.request.reserved != 0
        || request.request.operation != NG_FACTORY_CREATE_NORTHWARD
        || !request.request.input.objects[1].is_absent()
        || request.request.key.id == 0
        || request.request.key.generation == 0
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This verified table only issues native northward factories of this type.
    let Some(factory) = (unsafe { owned::borrow::<Factory<Shared<dyn PluginFactory>>>(handle) })
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The original app retains the exact native configuration through dispatch.
    let Some(config) = (unsafe { object::plugin_config(request.request.input.objects[0]) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let started = catch_unwind(AssertUnwindSafe(|| {
        let original = factory.binding.budget();
        let Ok(storage) = Prepared::<Shared<Instance>>::new(original) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let Ok(instance) = PreparedShared::<Instance>::try_new(original) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        // SAFETY: These contexts all belong to the same authenticated installation.
        let services = match unsafe { Services::retain(&request, original) } {
            Ok(services) => services,
            Err(
                NorthwardError::MemoryAdmission { .. } | NorthwardError::ResourceExhausted { .. },
            ) => {
                return NG_STATUS_RESOURCE_LIMIT;
            }
            Err(_) => return NG_STATUS_INVALID_BUFFER,
        };
        let original = original.clone();
        let config = Arc::clone(config);
        let create = factory.value.clone();
        let capabilities = create.capabilities();
        let binding = factory.binding.clone();
        let app_id = request.app_id;
        let generation = request.request.key.generation;
        // SAFETY: The host retains the request and receiving context through admission.
        unsafe {
            operation::start(
                factory.binding.handle(),
                factory.binding.budget(),
                request.request,
                output,
                AcknowledgementMode::Direct,
                move |input, _| async move {
                    if services.credit.grow(input.bytes().len()).is_err() {
                        return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                    }
                    let identity: NorthwardIdentity = match serde_json::from_slice(input.bytes()) {
                        Ok(identity) => identity,
                        Err(error) => {
                            return Reply::diagnostic(
                                NG_STATUS_INVALID_BUFFER,
                                &original,
                                format_args!("{error}"),
                            )
                        }
                    };
                    if let Err(error) = identity.retry_policy.validate() {
                        return Reply::diagnostic(
                            NG_STATUS_CONFIGURATION,
                            &original,
                            format_args!("{error}"),
                        );
                    }
                    let context = NorthwardInitContext {
                        installation_root: binding.installation_root().clone(),
                        allocation_budget: original.clone(),
                        extension_store: services.extension,
                        app_id,
                        app_name: identity.app_name,
                        config,
                        events_tx: services.ingress,
                        runtime: services.metadata,
                        retry_policy: identity.retry_policy,
                        observer_factory: services.observer,
                    };
                    drop(input);
                    match create.create_plugin(context).await {
                        Ok(plugin) => match instance.initialize(Instance {
                            plugin,
                            binding,
                            lifecycle: NativeLifecycle::default(),
                            generation,
                            capabilities,
                            _services: services.credit,
                        }) {
                            Ok(instance) => {
                                Reply::offered(OfferedObject::northward_instance(storage, instance))
                            }
                            Err(_) => Reply::status(NG_STATUS_RESOURCE_LIMIT),
                        },
                        Err(error) => northward_error(error, &original),
                    }
                },
            )
        }
    }));
    started.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Dispatch lifecycle or delivery work in the image that owns the original plugin.
///
/// # Safety
/// The app retains the exact native instance or issued ticket and the exclusive output.
pub unsafe extern "C" fn start_operation(
    raw: NgNativeObject,
    request: NgNorthwardOperationRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This synchronous call exclusively borrows the result.
    unsafe { output.write(ptr::null_mut()) };
    if raw.reserved != 0
        || request.request.reserved != 0
        || request.request.key.id == 0
        || request.request.key.generation == 0
        || request
            .request
            .input
            .objects
            .iter()
            .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    let opcode = request.request.operation;
    if opcode != NG_NORTHWARD_SUBMIT_DELIVERY
        && (request.receiving_bytes != 0
            || request.retained_bytes != 0
            || request.max_payload_bytes != 0
            || request.remaining_ns.is_some()
            || request.delivery_id != [0; 16]
            || request.request.input.bytes.len != 0
            || !request.request.input.bytes.data.is_null())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    if opcode == NG_NORTHWARD_WAIT_DELIVERY {
        // SAFETY: The original peer keeps its exact issued ticket alive through admission.
        return unsafe {
            northward_delivery::wait(raw, request.request, request.record_output, output)
        };
    }
    if raw.kind != NG_OBJECT_NORTHWARD_INSTANCE {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This verified table used the same object type when issuing the handle.
    let Some(instance) = (unsafe { owned::borrow::<Shared<Instance>>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if request.request.key.generation != instance.generation {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if opcode == NG_NORTHWARD_SUBMIT_DELIVERY {
        // SAFETY: The input and deadline callback belong to the original installing host.
        return unsafe { northward_delivery::submit(instance, request, output) };
    }
    if !matches!(opcode, NG_NORTHWARD_START | NG_NORTHWARD_STOP) {
        return NG_STATUS_INVALID_BUFFER;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let active = instance.clone();
        // SAFETY: The host retains the input and terminal receiver through admission.
        unsafe {
            operation::start(
                instance.binding.handle(),
                instance.binding.budget(),
                request.request,
                output,
                AcknowledgementMode::Direct,
                move |input, _| async move {
                    drop(input);
                    match opcode {
                        NG_NORTHWARD_START => active.start().await,
                        _ => active.stop().await,
                    }
                },
            )
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}
