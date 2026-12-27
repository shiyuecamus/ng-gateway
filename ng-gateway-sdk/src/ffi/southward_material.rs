//! Compile and verify exact channel material while retaining the original host admission.

use super::{
    abi::{
        NgFactoryHandle, NgNativeObject, NgOperationHandle, NgSouthwardMaterialRequest,
        NG_FACTORY_PREPARE_MATERIAL, NG_FACTORY_VERIFY_MATERIAL, NG_OBJECT_PREPARED_MATERIAL,
        NG_STATUS_CANCELLED, NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    engineering_sources::NativeEngineeringSources,
    factory::Factory,
    object::{self, DriverModel, OfferedObject},
    operation::{self, AcknowledgementMode, Reply, Retained},
    owned,
    revocation::NativeRevocationCheck,
    southward_instance::reserve_arc,
};
use crate::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    error::DriverError,
    ffi::owned::Prepared as OwnedPrepared,
    southward::{
        preparation::{Context, Prepared},
        DriverFactory, RuntimeChannel,
    },
};

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
    time::Instant,
};

enum MaterialWork {
    Prepare {
        admitted: usize,
        reservation: Shared<Retained>,
        storage: OwnedPrepared<Prepared>,
    },
    Verify(Prepared),
}

impl MaterialWork {
    /// # Safety
    /// The original same-image issued objects and exact host permits remain live through the call.
    unsafe fn receive(
        factory: &Factory<Shared<dyn DriverFactory>>,
        request: &NgSouthwardMaterialRequest,
        channel: &dyn RuntimeChannel,
    ) -> Result<Self, u32> {
        let original = factory.binding.budget();
        let supplied = request.operation.input.objects[1];
        match request.operation.operation {
            NG_FACTORY_PREPARE_MATERIAL if supplied.is_absent() => {
                let admitted = usize::try_from(request.admitted_bytes)
                    .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                let quote = factory
                    .value
                    .preparation_bytes(channel)
                    .map_err(|_| NG_STATUS_CONFIGURATION)?;
                if admitted == 0 || quote != admitted {
                    return Err(NG_STATUS_RESOURCE_LIMIT);
                }
                let storage = OwnedPrepared::new(original).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                // SAFETY: The host lends the actual pre-admitted retained material token.
                let reservation = unsafe { Retained::open(request.admission) }?;
                let reservation = Shared::try_new(original, || reservation)
                    .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                Ok(Self::Prepare {
                    admitted,
                    reservation,
                    storage,
                })
            }
            NG_FACTORY_VERIFY_MATERIAL
                if request.admitted_bytes == 0
                    && request.admission.context.is_null()
                    && request.admission.retain.is_none()
                    && request.admission.release.is_none() =>
            {
                // SAFETY: The host retained this exact issued material object and its byte receipt.
                let prepared = unsafe { borrow(supplied) }.ok_or(NG_STATUS_INVALID_BUFFER)?;
                if !prepared.resources().accepts(channel) {
                    return Err(NG_STATUS_CONFIGURATION);
                }
                Ok(Self::Verify(prepared.clone()))
            }
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    async fn run(
        self,
        factory: &dyn DriverFactory,
        context: Context,
        original: &ByteBudget,
    ) -> Reply {
        match self {
            Self::Prepare {
                admitted,
                reservation,
                storage,
            } => {
                let channel = Arc::clone(&context.channel);
                let retained = match factory.prepare_configuration(context).await {
                    Ok(Some(retained)) => retained,
                    Ok(None) => return Reply::status(NG_STATUS_CONFIGURATION),
                    Err(error) => return failure(error, original),
                };
                let bytes = retained.retained_bytes();
                if !retained.accepts(channel.as_ref()) || bytes == 0 || bytes > admitted {
                    return Reply::status(NG_STATUS_CONFIGURATION);
                }
                Reply::offered(OfferedObject::material(
                    storage,
                    Prepared::with_native(retained, reservation),
                ))
            }
            Self::Verify(prepared) => {
                let resources = Arc::clone(prepared.resources());
                match factory.verify_configuration(resources, context).await {
                    Ok(()) => Reply::status(NG_STATUS_OK),
                    Err(error) => failure(error, original),
                }
            }
        }
    }
}

/// Dispatch original preflight compilation or verification without installing a writer authority.
///
/// # Safety
/// The original factory, same-image objects, host count, byte permit and output stay retained.
pub unsafe extern "C" fn start(
    raw: NgFactoryHandle,
    request: NgSouthwardMaterialRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original host exclusively lends this complete operation slot.
    unsafe { output.write(ptr::null_mut()) };
    if request.operation.reserved != 0
        || !request.operation.input.bytes.is_absent()
        || request.operation.key.id == 0
        || request.operation.key.generation == 0
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The verified caller retains the original factory and exact converted channel.
    let (Some(factory), Some(DriverModel::Channel(channel))) = (unsafe {
        (
            owned::borrow::<Factory<Shared<dyn DriverFactory>>>(raw),
            object::driver_model(request.operation.input.objects[0]),
        )
    }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The original deadline stays borrowed until synchronous dispatch returns.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(deadline)) if deadline > Instant::now() => deadline,
            Ok(Some(_)) => return NG_STATUS_EXPIRED,
            Ok(None) => return NG_STATUS_INVALID_BUFFER,
            Err(code) => return code,
        };
        let original = factory.binding.budget();
        // SAFETY: The caller retains each of the original typed material inputs.
        let work = match unsafe { MaterialWork::receive(factory, &request, channel.as_ref()) } {
            Ok(work) => work,
            Err(code) => return code,
        };
        // SAFETY: The original host publishes its pre-installation comparison capability.
        let revocations =
            match unsafe { NativeRevocationCheck::from_abi(request.revocations, original) } {
                Ok(read) => read,
                Err(code) => return code,
            };
        let scope = DataLease::from(ByteLease::new(original.clone()));
        if reserve_arc::<NativeRevocationCheck>(&scope).is_err()
            || reserve_arc::<NativeEngineeringSources>(&scope).is_err()
        {
            return NG_STATUS_RESOURCE_LIMIT;
        }
        // SAFETY: The same material receiver retains the installed host source and CPU authorities.
        let engineering = match unsafe {
            NativeEngineeringSources::from_abi(
                request.engineering,
                request.operation.key.generation,
                original,
            )
        } {
            Ok(engineering) => engineering,
            Err(code) => return code,
        };
        let channel = Arc::clone(channel);
        let compiler = factory.value.clone();
        let installation_root = factory.binding.installation_root().clone();
        let owned_budget = original.clone();
        // SAFETY: The registered owner retains the real request and exclusive receiver.
        unsafe {
            operation::start(
                factory.binding.handle(),
                original,
                request.operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    drop(input);
                    let _lifetime = scope;
                    let context = Context {
                        installation_root,
                        originals: Arc::new(engineering),
                        channel,
                        deadline,
                        revocations: Arc::new(revocations),
                        cancel: Default::default(),
                    };
                    let signal = context.cancel.clone();
                    let work = work.run(&*compiler, context, &owned_budget);
                    tokio::pin!(work);
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            signal.cancel();
                            drop(work.await);
                            Reply::status(NG_STATUS_CANCELLED)
                        }
                        reply = &mut work => reply,
                    }
                },
            )
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Read the actual immutable result's retained material requirement.
///
/// # Safety
/// The exact original material and exclusive output stay live until return.
pub unsafe extern "C" fn retained_bytes(raw: NgNativeObject, output: *mut u64) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The caller retains the exact issuing image's prepared material object.
    let Some(material) = (unsafe { borrow(raw) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    match catch_unwind(AssertUnwindSafe(|| material.resources().retained_bytes())) {
        Ok(bytes) => {
            // SAFETY: The caller lends the complete output exclusively through the synchronous call.
            unsafe { output.write(bytes as u64) };
            NG_STATUS_OK
        }
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// # Safety
/// The exact same-image prepared material handle remains live for the specified borrow.
pub(super) unsafe fn borrow<'a>(raw: NgNativeObject) -> Option<&'a Prepared> {
    if raw.kind != NG_OBJECT_PREPARED_MATERIAL || raw.reserved != 0 {
        return None;
    }
    // SAFETY: Only the original issuer's verified caller lends this pointer through the borrow.
    unsafe { owned::borrow(raw.handle) }
}

fn failure(error: DriverError, budget: &ByteBudget) -> Reply {
    let status = match &error {
        DriverError::ConfigurationError(_) | DriverError::ValidationError(_) => {
            NG_STATUS_CONFIGURATION
        }
        DriverError::Timeout(_) => NG_STATUS_EXPIRED,
        DriverError::ServiceUnavailable => NG_STATUS_RESOURCE_RETIRED,
        DriverError::ResourceExhausted { .. } | DriverError::DataAdmission => {
            return Reply::status(NG_STATUS_RESOURCE_LIMIT)
        }
        _ => NG_STATUS_PLUGIN_FAILURE,
    };
    Reply::diagnostic(status, budget, format_args!("{error}"))
}
