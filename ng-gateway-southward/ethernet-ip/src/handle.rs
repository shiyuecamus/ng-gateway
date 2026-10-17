//! Ethernet/IP southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It wraps an `EipSessionPool` of multiple CIP sessions and provides:
//! - batched tag reads distributed across the pool (uplink)
//! - tag writes (downlink)

use super::types::{EthernetIpChannel, EthernetIpDevice};
use crate::{
    control::{ControlDiagnostic, FailedBatch, WriteFailure},
    pool::EipSessionPool,
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlContext, ControlOutcome, ControlSendPhase},
    control_binding::{ControlBinding, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
    southward::{
        concurrency::CollectorConcurrencyProfile, supervised::SouthwardHandle, CollectItem,
        CollectionGroupKey, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    value::NGValue,
};
use std::{sync::Arc, time::Duration as StdDuration};

/// Ethernet/IP data-plane handle.
pub struct EthernetIpHandle {
    pub(crate) inner: Arc<EthernetIpChannel>,
    pub(crate) staging: Arc<ng_gateway_sdk::ingress::PendingIngressBudget>,
    /// Published snapshot of the pool owned by the current supervised attempt.
    pool: ArcSwapOption<EipSessionPool>,
}

impl EthernetIpHandle {
    /// ASCII: "ENCH"
    const KIND_ETH_CHANNEL: u32 = 0x454E_4348;

    pub(crate) fn new(
        inner: Arc<EthernetIpChannel>,
        staging: Arc<ng_gateway_sdk::ingress::PendingIngressBudget>,
    ) -> Self {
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
        writes: Vec<crate::control::PreparedTagWrite>,
        context: ControlContext,
        phase: ControlSendPhase,
    ) -> DriverResult<ControlOutcome> {
        let actual = crate::control::binding(context.target().binding.authority_id, &writes);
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
            .validate_completion_evidence(crate::control::completion_envelope_bound())
            .await?;
        let profile = self.inner.config.scalar_profile()?;
        let pool = self.load_pool()?;
        let slot = pool.pick()?;
        let mut lease = tokio::select! {
            biased;
            _ = pool.cancellation.cancelled()=>return Err(DriverError::ServiceUnavailable),
            _ = context.cancellation().cancelled()=>return Err(DriverError::ServiceUnavailable),
            result=tokio::time::timeout_at(context.deadline().into(),slot.client.lock())=>result.map_err(|_| DriverError::Timeout(StdDuration::ZERO))?,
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
            let options = match rust_ethernet_ip::request::RequestOptions::new(
                context.deadline(),
                context.cancellation().clone(),
                pool.cancellation.clone(),
                self.inner.config.message_mode.into(),
                self.inner.config.max_response_bytes,
                profile,
                (&self.inner.config).into(),
            ) {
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
            let result = match rust_ethernet_ip::control::PreparedWrite::new(
                current,
                &write.address,
                write.value,
                options,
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
                        let client = rust_ethernet_ip::EipClient::from(prepared);
                        if pool.check().is_ok() {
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
                    prepared.send().await
                }
                Err(failure) => Err(failure),
            };
            let completion = match result {
                Ok(completion) => completion,
                Err(failure) => {
                    let started =
                        failure.stage == rust_ethernet_ip::control::FailureStage::WriterEntered;
                    let diagnostic = ControlDiagnostic::from(format_args!("{}", failure.error));
                    let native_status = match failure.error {
                        rust_ethernet_ip::error::EtherNetIpError::ServiceRejected {
                            service,
                            general_status,
                            additional_status,
                        } => Some(rust_ethernet_ip::request::ServiceStatus {
                            service,
                            general_status,
                            additional_status,
                        }),
                        _ => None,
                    };
                    if let Some(client) = failure.client {
                        if pool.check().is_ok() {
                            *lease = Some(client);
                            drop(retirement.disarm());
                        }
                    }
                    return FailedBatch {
                        accepted,
                        total,
                        failure: if started {
                            WriteFailure::Indeterminate {
                                diagnostic,
                                native_status,
                                observed_write_reply: failure.observed_write_reply,
                            }
                        } else {
                            WriteFailure::NotSent {
                                diagnostic,
                                preparation_status: native_status,
                            }
                        },
                    }
                    .try_into();
                }
            };
            current = completion.client;
            if completion.status.general_status != 0 {
                if pool.check().is_ok() {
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
            ControlBindingRequest::Point { device, .. }
            | ControlBindingRequest::Action { device, .. } => *device,
        };
        if device.channel_id() != self.inner.id {
            return Err(DriverError::ValidationError(
                "EtherNet/IP device does not belong to this channel".into(),
            ));
        }
        Ok(crate::control::binding(
            authority_id,
            &crate::control::prepare(request, self.inner.config.scalar_profile()?)?,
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

    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: ng_gateway_sdk::collection::CollectionContext,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        self.collect(items, context).await
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        if context.target().channel_id != self.inner.id
            || context.target().device_id != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "control route does not match this EtherNet/IP device/channel".into(),
            ));
        }
        let writes = crate::control::prepare(
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: action.as_ref(),
                parameters: &parameters,
            },
            self.inner.config.scalar_profile()?,
        )?;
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
        if context.target().channel_id != self.inner.id
            || context.target().device_id != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "control route does not match this EtherNet/IP device/channel".into(),
            ));
        }
        let writes = crate::control::prepare(
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value,
            },
            self.inner.config.scalar_profile()?,
        )?;
        self.dispatch_writes(writes, context, ControlSendPhase::ParameterWrite)
            .await
    }
}

#[cfg(test)]
#[path = "../tests/unit/handle.rs"]
mod tests;
