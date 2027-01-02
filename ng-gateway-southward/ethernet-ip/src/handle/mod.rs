//! Ethernet/IP southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It wraps an `EipSessionPool` of multiple CIP sessions and provides:
//! - batched tag reads distributed across the pool (uplink)
//! - tag writes (downlink)

use super::types::{EthernetIpChannel, EthernetIpDevice};
use crate::{
    control::{self, ControlDiagnostic, FailedBatch, PreparedTagWrite, WriteFailure},
    operation::Input,
    pool::EipSessionPool,
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    generation::CapabilityVersion,
    value::NGValue,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{
        concurrency::CollectorConcurrencyProfile, supervised::SouthwardHandle, CollectItem,
        CollectionGroupKey, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
};
use rust_ethernet_ip::client::{
    operation::Operation,
    write::{WriteLimits, WritePlan},
};
use std::{sync::Arc, time::Duration as StdDuration};
use tokio::time;

/// Ethernet/IP data-plane handle.
pub struct EthernetIpHandle {
    pub(crate) inner: Arc<EthernetIpChannel>,
    pub(crate) staging: ByteBudget,
    /// Published snapshot of the pool owned by the current supervised attempt.
    pool: ArcSwapOption<EipSessionPool>,
}

impl EthernetIpHandle {
    /// ASCII: "ENCH"
    const KIND_ETH_CHANNEL: u32 = 0x454E_4348;

    pub(crate) fn new(inner: Arc<EthernetIpChannel>, staging: ByteBudget) -> Self {
        Self {
            inner,
            staging,
            pool: ArcSwapOption::from(None),
        }
    }

    /// Attach a connected session pool for this attempt.
    pub(crate) fn attach_pool(&self, pool: Arc<EipSessionPool>) {
        self.pool.store(Some(pool));
    }

    /// Detach session pool and return the previous pool for graceful shutdown.
    pub(crate) fn detach_pool(&self) -> Option<Arc<EipSessionPool>> {
        self.pool.swap(None)
    }

    pub(crate) fn load_pool(&self) -> DriverResult<Arc<EipSessionPool>> {
        self.pool.load_full().ok_or(DriverError::ServiceUnavailable)
    }

    async fn dispatch_writes(
        &self,
        writes: Vec<PreparedTagWrite>,
        context: ControlContext,
        phase: ControlSendPhase,
    ) -> DriverResult<ControlOutcome> {
        let actual = control::binding(context.target().binding.authority_id, &writes);
        if !context.target().binding.covers(&actual) {
            return Err(DriverError::ValidationError(
                "Prepared CIP writes exceed physical authorization".into(),
            ));
        }
        if writes.is_empty() {
            return Err(DriverError::ValidationError(
                "Empty CIP control batch".into(),
            ));
        }
        context.remaining()?;
        context
            .validate_completion_evidence(control::completion_envelope_bound())
            .await?;
        let pool = self.load_pool()?;
        let slot = pool.pick()?;
        let mut lease = tokio::select! {
            biased;
            _ = pool.cancellation.cancelled()=>return Err(DriverError::ServiceUnavailable),
            _ = context.cancellation().cancelled()=>return Err(DriverError::ServiceUnavailable),
            result=time::timeout_at(context.deadline().into(),slot.client.lock())=>result.map_err(|_| DriverError::Timeout(StdDuration::ZERO))?,
        };
        pool.check()?;
        let mut current = lease.take().ok_or_else(|| {
            pool.retire();
            DriverError::ServiceUnavailable
        })?;
        // A caller may drop this future without polling a native error completion.
        let retirement = pool.cancellation.clone().drop_guard();
        let mut accepted = 0usize;
        let total = writes.len();
        let mut granted = false;
        for write in writes {
            let options: Result<Operation, DriverError> = Input {
                deadline: context.deadline(),
                response_bytes: self.inner.config.max_response_bytes,
                request: context.cancellation().clone().into(),
                session: pool.cancellation.clone(),
            }
            .try_into();
            let options = match options {
                Ok(options) => options,
                Err(error) => {
                    if pool.check().is_ok() {
                        *lease = Some(current);
                        drop(retirement.disarm());
                    }
                    return FailedBatch {
                        accepted,
                        total,
                        failure: WriteFailure::NotSent {
                            diagnostic: ControlDiagnostic::from(format_args!("{error}")),
                            preparation_status: None,
                        },
                    }
                    .try_into();
                }
            };
            let result = match WritePlan::prepare(
                current,
                &write.address,
                write.value,
                options,
                WriteLimits {
                    value_bytes: self.inner.config.max_variable_bytes,
                },
            )
            .await
            {
                Ok(prepared) => {
                    let permission = if granted {
                        context.remaining().map(|_| ())
                    } else {
                        tokio::select! {
                            biased;
                            _=pool.cancellation.cancelled()=>Err(DriverError::ServiceUnavailable),
                            _=context.cancellation().cancelled()=>Err(DriverError::ServiceUnavailable),
                            result=context.before_send(phase)=>result,
                        }
                    };
                    if let Err(error) = permission {
                        let mut client = prepared.into_client();
                        if pool.check().is_ok() {
                            client
                                .finish_operation()
                                .map_err(|error| DriverError::SessionError(error.to_string()))?;
                            *lease = Some(client);
                            drop(retirement.disarm());
                        }
                        return FailedBatch {
                            accepted,
                            total,
                            failure: WriteFailure::NotSent {
                                diagnostic: ControlDiagnostic::from(format_args!("{error}")),
                                preparation_status: None,
                            },
                        }
                        .try_into();
                    }
                    granted = true;
                    prepared.dispatch().await
                }
                Err(failure) => Err(failure),
            };
            let completion = match result {
                Ok(completion) => completion,
                Err(failure) => {
                    let mut failure = *failure;
                    if let Some(mut client) = failure.client.take() {
                        if pool.check().is_ok() {
                            client
                                .finish_operation()
                                .map_err(|error| DriverError::SessionError(error.to_string()))?;
                            *lease = Some(client);
                            drop(retirement.disarm());
                        }
                    }
                    return FailedBatch {
                        accepted,
                        total,
                        failure: failure.into(),
                    }
                    .try_into();
                }
            };
            current = completion.client;
            if completion.status.status != 0 {
                if pool.check().is_ok() {
                    current
                        .finish_operation()
                        .map_err(|error| DriverError::SessionError(error.to_string()))?;
                    *lease = Some(current);
                    drop(retirement.disarm());
                }
                return FailedBatch {
                    accepted,
                    total,
                    failure: WriteFailure::Rejected(completion.status),
                }
                .try_into();
            }
            accepted += 1;
        }
        if pool.check().is_ok() {
            current
                .finish_operation()
                .map_err(|error| DriverError::SessionError(error.to_string()))?;
            *lease = Some(current);
            drop(retirement.disarm());
        }
        Ok(ControlOutcome::ServiceAccepted {
            response: Some(serde_json::json!({"acceptedRequests":accepted})),
        })
    }
}

#[async_trait]
impl SouthwardHandle for EthernetIpHandle {
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        self.inner.config.validate()?;
        let device = match &request {
            ControlBindingRequest::Method { .. } => {
                return Err(DriverError::CapabilityNotSupported {
                    capability_id: "control.method".into(),
                })
            }
            ControlBindingRequest::Point { device, .. }
            | ControlBindingRequest::Action { device, .. } => *device,
        };
        if device.channel_id() != self.inner.id {
            return Err(DriverError::ValidationError(
                "EtherNet/IP device does not belong to this channel".into(),
            ));
        }
        let bytes = control::working_bytes(
            &request,
            self.inner.config.value_codec()?,
            self.inner.config.max_variable_bytes,
            self.inner.config.max_response_bytes,
            self.inner.config.max_points,
        )?;
        if bytes > self.inner.config.max_pending_bytes {
            return Err(DriverError::ResourceExhausted {
                resource: "CIP control working capacity".into(),
            });
        }
        let _working =
            self.staging
                .reserve(bytes)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "CIP control preparation".into(),
                })?;
        Ok(control::binding(
            authority_id,
            &control::prepare(request, self.inner.config.value_codec()?)?,
        ))
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        device
            .downcast_ref::<EthernetIpDevice>()
            .map(|d| CollectionGroupKey::from_u64(Self::KIND_ETH_CHANNEL, d.channel_id as u64))
    }

    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::concurrent(usize::from(self.inner.config.pool_size))
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        let pool = self.pool.load_full()?;
        Some(SessionCapabilities {
            version: CapabilityVersion::initial(),
            pdu_bytes: 504,
            namespace_version: 0,
            max_items_per_request: u32::from(self.inner.config.batch_size),
            max_in_flight_requests: pool.len().min(u16::MAX as usize) as u16,
        })
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        self.compile_plan(items, expected, plan_key, budget)
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        self.execute_plan(plan, context).await
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        if i32::from(context.target().channel_id) != self.inner.id
            || i32::from(context.target().device_id) != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "control route does not match this EtherNet/IP device/channel".into(),
            ));
        }
        let request = ControlBindingRequest::Action {
            device: device.as_ref(),
            action: action.as_ref(),
            parameters: &parameters,
        };
        let bytes = control::working_bytes(
            &request,
            self.inner.config.value_codec()?,
            self.inner.config.max_variable_bytes,
            self.inner.config.max_response_bytes,
            self.inner.config.max_points,
        )?;
        if bytes > self.inner.config.max_pending_bytes {
            return Err(DriverError::ResourceExhausted {
                resource: "CIP control working capacity".into(),
            });
        }
        let _working =
            self.staging
                .reserve(bytes)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "shared CIP control working bytes".into(),
                })?;
        let writes = control::prepare(request, self.inner.config.value_codec()?)?;
        self.dispatch_writes(writes, context, ControlSendPhase::Action)
            .await
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        if i32::from(context.target().channel_id) != self.inner.id
            || i32::from(context.target().device_id) != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "control route does not match this EtherNet/IP device/channel".into(),
            ));
        }
        let request = ControlBindingRequest::Point {
            device: device.as_ref(),
            point: point.as_ref(),
            value,
        };
        let bytes = control::working_bytes(
            &request,
            self.inner.config.value_codec()?,
            self.inner.config.max_variable_bytes,
            self.inner.config.max_response_bytes,
            self.inner.config.max_points,
        )?;
        if bytes > self.inner.config.max_pending_bytes {
            return Err(DriverError::ResourceExhausted {
                resource: "CIP control working capacity".into(),
            });
        }
        let _working =
            self.staging
                .reserve(bytes)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "shared CIP control working bytes".into(),
                })?;
        let writes = control::prepare(request, self.inner.config.value_codec()?)?;
        self.dispatch_writes(writes, context, ControlSendPhase::ParameterWrite)
            .await
    }
}

#[cfg(test)]
#[path = "../../tests/unit/handle/mod.rs"]
mod tests;
