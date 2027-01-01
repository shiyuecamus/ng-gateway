//! Execute a host-prepared polling group and retain the real result until disposition.

use super::{driver_failure, view, DriverInstance};
#[cfg(ng_measurement)]
use crate::ffi::preparation_measurement::Capture;
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
    collection::{
        compiled::CompiledProtocolPlan,
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, CollectionOutcome, PointCollectionStatus,
    },
    error::DriverError,
    ffi::{
        abi::{
            NgCollectionCoverage, NgCollectionIdentity, NgCollectionPlanCacheKey,
            NgCollectionReceiver, NgCollectionResult, NgNativeObject, NgOperationHandle,
            NgSouthwardCollectionPlan, NgSouthwardCollectionRequest, NG_COLLECTION_MISSING,
            NG_COLLECTION_OBSERVED, NG_COLLECTION_UNAVAILABLE, NG_OBJECT_COLLECTION_OUTCOME,
            NG_OBJECT_COLLECTION_PLAN, NG_SAMPLE_ATTRIBUTE_BATCH, NG_SAMPLE_TELEMETRY_BATCH,
            NG_SOUTHWARD_COLLECT, NG_STATUS_CANCELLED, NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SAMPLE_UNAVAILABLE,
        },
        object::{self, DriverModel, OfferedObject},
        operation::{self, AcknowledgementMode, Reply},
        owned::{self, Prepared},
        sample_batch::Source,
    },
    southward::{types::DataPointType, CollectItem, RuntimePoint},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, CapabilityVersion, SessionGeneration},
    key::{PointKey, SnapshotScope},
};

use std::{
    alloc::Layout,
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice, str,
    sync::Arc,
    time::Instant,
};

pub(in crate::ffi) struct PreparedCollection {
    compiled: Arc<dyn CompiledProtocolPlan>,
    plan: Arc<CollectionPlan>,
    instance: Shared<DriverInstance>,
}

fn decode_cache_key(raw: NgCollectionPlanCacheKey) -> Result<CollectionPlanCacheKey, u32> {
    if raw.reserved != [0; 6]
        || raw.capabilities.known != 1
        || raw.capabilities.reserved != [0; 5]
        || raw.concurrency_profile == 0
    {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    let activation_generation = ActivationGeneration::from_raw(raw.activation_generation)
        .ok_or(NG_STATUS_INVALID_BUFFER)?;
    let session_generation =
        SessionGeneration::from_raw(raw.session_generation).ok_or(NG_STATUS_INVALID_BUFFER)?;
    let version =
        CapabilityVersion::from_raw(raw.capabilities.version).ok_or(NG_STATUS_INVALID_BUFFER)?;
    Ok(CollectionPlanCacheKey {
        activation_generation,
        session_generation,
        capabilities: SessionCapabilities {
            version,
            pdu_bytes: raw.capabilities.pdu_bytes,
            namespace_version: raw.capabilities.namespace_version,
            max_items_per_request: raw.capabilities.max_items_per_request,
            max_in_flight_requests: raw.capabilities.max_in_flight_requests,
        },
        concurrency_profile: raw.concurrency_profile,
    })
}

impl PreparedCollection {
    /// # Safety
    /// The original host lends the complete group, expected point list and model handles.
    unsafe fn from_abi(
        instance: &Shared<DriverInstance>,
        raw: NgSouthwardCollectionPlan,
    ) -> Result<Self, u32> {
        let budget = &instance.pending;
        let cache_key = decode_cache_key(raw.cache_key)?;
        if raw.ingress_generation.session_epoch == 0
            || raw.ingress_generation.session_epoch != cache_key.session_generation.get()
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        // SAFETY: The host retains both complete request arrays through this function.
        let (devices, expected) = unsafe {
            (
                view(raw.devices, raw.device_count, budget.limit())?,
                view(raw.expected, raw.expected_count, budget.limit())?,
            )
        };
        if devices.is_empty() || expected.is_empty() {
            return Err(NG_STATUS_CONFIGURATION);
        }
        let mut point_arrays = ByteLease::new(budget.clone());
        let mut items: Buffer<CollectItem> = Buffer::try_with_capacity(budget, devices.len())
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        for entry in devices {
            // SAFETY: This device is a verified same-image model retained by the caller.
            let Some(DriverModel::Device(device)) = (unsafe { object::driver_model(entry.device) })
            else {
                return Err(NG_STATUS_INVALID_BUFFER);
            };
            if device.channel_id() != instance.channel_id {
                return Err(NG_STATUS_CONFIGURATION);
            }
            // SAFETY: The original host also lends this device's complete observation array.
            let points = unsafe { view(entry.points, entry.point_count, budget.limit()) }?;
            let layout = Layout::array::<Arc<dyn RuntimePoint>>(points.len())
                .and_then(|points| Layout::new::<[usize; 2]>().extend(points))
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
                .0
                .pad_to_align();
            if points.is_empty() {
                return Err(NG_STATUS_CONFIGURATION);
            }
            if !point_arrays.grow(layout.size()) {
                return Err(NG_STATUS_RESOURCE_LIMIT);
            }
            let mut retained = Buffer::try_with_capacity(budget, points.len())
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
            for raw_point in points {
                // SAFETY: The issuing image owns this exact point model.
                let Some(DriverModel::Point(point)) = (unsafe { object::driver_model(*raw_point) })
                else {
                    return Err(NG_STATUS_INVALID_BUFFER);
                };
                if point.device_id() != device.id() {
                    return Err(NG_STATUS_CONFIGURATION);
                }
                retained
                    .try_push_with(|| Arc::clone(point))
                    .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
            }
            items
                .try_push_with(|| (Arc::clone(device), Arc::from(&retained[..])))
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        }
        let mut specs = Buffer::try_with_capacity(budget, expected.len())
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        for spec in expected {
            if spec.reserved != [0; 3] {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            let key = PointKey::from_raw(spec.point_key_id.slot, spec.point_key_id.generation)
                .ok_or(NG_STATUS_INVALID_BUFFER)?;
            let scope = SnapshotScope::from_u8(spec.scope).ok_or(NG_STATUS_INVALID_BUFFER)?;
            let kind = match spec.kind {
                NG_SAMPLE_ATTRIBUTE_BATCH => DataPointType::Attribute,
                NG_SAMPLE_TELEMETRY_BATCH => DataPointType::Telemetry,
                _ => return Err(NG_STATUS_INVALID_BUFFER),
            };
            // SAFETY: The same original host lends each exact length-delimited key.
            let raw_key = unsafe { view(spec.key.data, spec.key.len, budget.limit()) }?;
            let point_key = str::from_utf8(raw_key).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
            specs
                .try_push_with(|| CollectionPointSpec {
                    device_id: spec.device_id,
                    point_id: spec.point_id,
                    key,
                    scope,
                    point_key,
                    kind,
                })
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        }
        let plan =
            CollectionPlan::new(specs.iter().copied(), budget.clone()).map_err(
                |error| match error {
                    DriverError::ResourceExhausted { .. } => NG_STATUS_RESOURCE_LIMIT,
                    _ => NG_STATUS_CONFIGURATION,
                },
            )?;
        drop(specs);
        // Verify exact 1:1 correspondence between runtime items and host-expected points.
        let mut seen = Buffer::try_new(budget, plan.points().len(), |_| false)
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        let mut item_point_count = 0usize;
        for (device, points) in items.iter() {
            item_point_count = item_point_count
                .checked_add(points.len())
                .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
            for point in points.iter() {
                let Some(index) = plan.point_index(point.id()) else {
                    return Err(NG_STATUS_CONFIGURATION);
                };
                let actual = &plan.points()[index];
                if seen[index]
                    || actual.device_id != device.id()
                    || actual.scope != point.snapshot_scope()
                    || actual.kind != point.r#type()
                    || actual.point_key.as_ref() != point.key()
                {
                    return Err(NG_STATUS_CONFIGURATION);
                }
                seen[index] = true;
            }
        }
        drop(seen);
        if item_point_count != plan.points().len() {
            return Err(NG_STATUS_CONFIGURATION);
        }
        let compiled = instance
            .driver
            .compile_collection_plan(
                raw.ingress_generation
                    .try_into()
                    .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
                &items,
                &plan,
                cache_key,
                budget,
            )
            .map_err(|error| match error {
                DriverError::ResourceExhausted { .. } | DriverError::DataAdmission => {
                    NG_STATUS_RESOURCE_LIMIT
                }
                DriverError::ServiceUnavailable => NG_STATUS_SAMPLE_UNAVAILABLE,
                DriverError::ConfigurationError(_) | DriverError::ValidationError(_) => {
                    NG_STATUS_CONFIGURATION
                }
                _ => NG_STATUS_PLUGIN_FAILURE,
            })?;
        drop(items);
        drop(point_arrays);
        Ok(Self {
            compiled,
            plan,
            instance: instance.clone(),
        })
    }
}

/// Prepare one reusable group against the original driver's converted models.
///
/// # Safety
/// The original instance, same-image models, expected keys and exclusive output stay live.
pub unsafe extern "C" fn prepare(
    driver: NgNativeObject,
    raw: NgSouthwardCollectionPlan,
    output: *mut NgNativeObject,
) -> u32 {
    #[cfg(ng_measurement)]
    let _allocations = Capture::begin();
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host lends the entire result exclusively.
    unsafe { output.write(NgNativeObject::absent()) };
    // SAFETY: Only the issuer's retained driver object is accepted.
    let Some(instance) = (unsafe { DriverInstance::borrow(driver) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if raw.generation != instance.generation {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let prepared = catch_unwind(AssertUnwindSafe(|| {
        let storage = Prepared::<Shared<PreparedCollection>>::new(&instance.pending)
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        // SAFETY: The original topologies and exact keys remain live in this call.
        let group = unsafe { PreparedCollection::from_abi(instance, raw) }?;
        let group =
            Shared::try_new(&instance.pending, || group).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        Ok(NgNativeObject {
            kind: NG_OBJECT_COLLECTION_PLAN,
            handle: storage.publish(group),
            reserved: 0,
        })
    }));
    match prepared {
        Ok(Ok(object)) => {
            // SAFETY: The host still lends this output exclusively.
            unsafe { output.write(object) };
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

/// Start the real driver operation with the original host identity and deadline.
///
/// # Safety
/// The instance and plan come from this table, and all request and output owners stay live.
pub unsafe extern "C" fn start(
    driver: NgNativeObject,
    request: NgSouthwardCollectionRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host initially lends an exclusive output without an owner.
    unsafe { output.write(ptr::null_mut()) };
    let operation = request.operation;
    let group = operation.input.objects[0];
    if operation.operation != NG_SOUTHWARD_COLLECT
        || operation.key.id == 0
        || operation.key.generation == 0
        || operation.reserved != 0
        || !operation.input.bytes.is_absent()
        || !operation.input.objects[1].is_absent()
        || group.kind != NG_OBJECT_COLLECTION_PLAN
        || group.reserved != 0
        || request.identity.attempt == 0
        || request.identity.generation.session_epoch == 0
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The issuer's exact driver is retained through dispatch.
    let Some(instance) = (unsafe { DriverInstance::borrow(driver) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if operation.key.generation != instance.generation || !instance.lifecycle.active() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    // SAFETY: The same host retains this exact issued group throughout dispatch.
    let Some(group) = (unsafe { owned::borrow::<Shared<PreparedCollection>>(group.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if !Shared::ptr_eq(&group.instance, instance) {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The host retains the original deadline authority during this call.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(deadline)) if Instant::now() < deadline => deadline,
            Ok(Some(_)) => return NG_STATUS_EXPIRED,
            Ok(None) => return NG_STATUS_INVALID_BUFFER,
            Err(code) => return code,
        };
        let Ok(generation) = request.identity.generation.try_into() else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let identity = CollectionIdentity {
            generation,
            attempt: request.identity.attempt,
        };
        let Ok(storage) = Prepared::<CollectionOutcome>::new(&instance.pending) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let group = group.clone();
        // SAFETY: This dispatcher retains the original host input and receiver before returning.
        unsafe {
            operation::start(
                instance.binding.handle(),
                instance.binding.budget(),
                operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    drop(input);
                    let instance = &group.instance;
                    let budget = &instance.pending;
                    let context = match CollectionContext::from_cancellation(
                        identity,
                        Arc::clone(&group.plan),
                        deadline,
                        cancel.clone().into(),
                    ) {
                        Ok(context) => context,
                        Err(error) => return collection_failure(error, budget),
                    };
                    let outcome = context
                        .run(async {
                            let _running = instance
                                .lifecycle
                                .running()
                                .await
                                .ok_or(DriverError::ServiceUnavailable)?;
                            instance
                                .driver
                                .execute_compiled_plan(&group.compiled, context.clone())
                                .await
                        })
                        .await;
                    if cancel.is_cancelled() {
                        return Reply::status(NG_STATUS_CANCELLED);
                    }
                    match outcome {
                        Ok(outcome) if outcome.belongs_to(&context) => {
                            Reply::offered(OfferedObject::collection(storage, outcome))
                        }
                        Ok(_) => Reply::status(NG_STATUS_RESOURCE_RETIRED),
                        Err(error) => collection_failure(error, budget),
                    }
                },
            )
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Lend the retained result, including its full coverage and sample batch, to the current host.
///
/// # Safety
/// The same-image outcome and exclusive visitor context remain valid through the callback.
pub unsafe extern "C" fn visit(object: NgNativeObject, visitor: NgCollectionReceiver) -> u32 {
    if object.kind != NG_OBJECT_COLLECTION_OUTCOME || object.reserved != 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Some(receive) = visitor.receive else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The host retains the original offered collection outcome through this visit.
    let Some(outcome) = (unsafe { owned::borrow::<CollectionOutcome>(object.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let identity = outcome.identity();
    let source = Source(outcome.data());
    let view = NgCollectionResult {
        identity: NgCollectionIdentity {
            generation: identity.generation.into(),
            attempt: identity.attempt,
        },
        context: ptr::from_ref(outcome).cast(),
        coverage_count: outcome.coverage().len() as u64,
        coverage: Some(coverage),
        samples: source.table(),
    };
    // SAFETY: All pointers in this synchronous offer retain their original backing until return.
    unsafe { receive(visitor.context, view) }
}

unsafe extern "C" fn coverage(
    context: *const c_void,
    output: *mut NgCollectionCoverage,
    count: u64,
) -> u32 {
    // SAFETY: The original visiting callback retains the exact result during this short borrow.
    let Some(outcome) = (unsafe { context.cast::<CollectionOutcome>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let source = outcome.coverage();
    if count != source.len() as u64 || output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The receiver lends the complete initialized output array exclusively.
    let output = unsafe { slice::from_raw_parts_mut(output, source.len()) };
    for (to, from) in output.iter_mut().zip(source) {
        *to = NgCollectionCoverage {
            point_id: from.point_id,
            status: match from.status {
                PointCollectionStatus::Observed => NG_COLLECTION_OBSERVED,
                PointCollectionStatus::Unavailable => NG_COLLECTION_UNAVAILABLE,
                PointCollectionStatus::Missing => NG_COLLECTION_MISSING,
            },
        };
    }
    NG_STATUS_OK
}

fn collection_failure(error: DriverError, budget: &ByteBudget) -> Reply {
    match error {
        DriverError::Timeout(_) => {
            Reply::diagnostic(NG_STATUS_EXPIRED, budget, format_args!("{error}"))
        }
        DriverError::ServiceUnavailable => Reply::status(NG_STATUS_SAMPLE_UNAVAILABLE),
        error => driver_failure(error, budget),
    }
}
