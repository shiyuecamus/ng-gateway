//! Bind an immutable native collection plan to its issuing driver and original host inputs.

use super::{NativeObject, NativeOperation, OperationInput};
#[cfg(ng_measurement)]
use crate::collection_observation;
use crate::{factory::FactoryError, southward_instance::SouthwardDeviceObjects};
use ng_gateway_models::collection::CollectionPlanCacheKey;
use ng_gateway_runtime::allocation::{Buffer, PreparedShared, Shared};
use ng_gateway_sdk::{
    collection::{plan::CollectionPlan, CollectionContext},
    ffi::abi::{
        NgByteSlice, NgCollectionPlanCacheKey, NgCollectionPointSpec, NgNativeObject,
        NgOperationKey, NgPointKey, NgSessionCapabilities, NgSouthwardCollectionPlan,
        NG_OBJECT_COLLECTION_PLAN, NG_SAMPLE_ATTRIBUTE_BATCH, NG_SAMPLE_TELEMETRY_BATCH,
        NG_STATUS_CANCELLED, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
    },
    ingress::IngressGeneration,
    southward::types::DataPointType,
};
use std::{ffi::c_void, ptr::NonNull, sync::Arc, time::Instant};

/// One original native group, reusable only with the exact host-validated point plan.
pub struct NativeCollectionPlan {
    handle: NonNull<c_void>,
    pub(super) instance: Shared<NativeObject>,
    expected: Arc<CollectionPlan>,
}

// SAFETY: The issuing table retains one immutable reusable plan. It releases only with final ownership.
unsafe impl Send for NativeCollectionPlan {}
// SAFETY: Each shared borrow starts an independent operation using the immutable, retained group.
unsafe impl Sync for NativeCollectionPlan {}

impl NativeCollectionPlan {
    /// Compile and admit one reusable native protocol collection plan bound to `cache_key`.
    pub fn prepare(
        instance: Shared<NativeObject>,
        generation: u64,
        ingress_generation: IngressGeneration,
        cache_key: CollectionPlanCacheKey,
        devices: &[SouthwardDeviceObjects],
        expected: Arc<CollectionPlan>,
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
            #[cfg(ng_measurement)]
            collection_observation::preparing();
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

    pub(super) fn borrow(&self) -> NgNativeObject {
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

impl NativeOperation {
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
}
