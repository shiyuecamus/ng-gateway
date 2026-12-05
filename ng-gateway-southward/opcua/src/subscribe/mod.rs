//! Attempt-scoped subscription admission over one immutable namespace snapshot.

use super::capacity::SubscriptionCapacity;
use crate::{
    types::{MonitoredItemFailureKind, PointMeta, PointSnapshot},
    value_codec::{arc_bytes, NativeValue, OpcUaCodec, ScalarProjection},
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{sample::PointSample, value::NGValue};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, SampleIngress},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::{
        types::{DataPointType, Status},
        RuntimePoint,
    },
    supervision::protocol::ReconnectHandle,
};
use opcua_client::{
    callback::SubscriptionCallback,
    services::{CreateMonitoredItems, CreateSubscription},
    MonitoredItem, Session, SubscriptionCallbacks,
};
use opcua_types::{
    admission::DecodeScope, enums::MonitoringMode, DataValue, EncodingResult,
    Error as OpcuaTypesError, MonitoredItemCreateRequest, MonitoringParameters, NodeId,
    ReadValueId, TimestampsToReturn,
};
use std::{alloc::Layout, mem, sync::Arc, time::Instant};

/// A complete set of unique physical nodes; limits never truncate engineering intent.
pub(super) struct SubscriptionPlan<'a> {
    /// One address for every physical node; logical aliases remain in the snapshot.
    nodes: Vec<&'a NodeId>,
    /// Maximum physical nodes assigned to each native subscription.
    per_subscription: usize,
    /// Maximum operations in each native CreateMonitoredItems request.
    per_call: usize,
}

/// One immutable native publication source, shared by every subscription in an
/// attempt. Failure fences the captured generation before requesting a rebuild.
pub(super) struct CallbackSource {
    /// Host admission owner; callbacks cannot substitute a newer generation.
    pub(super) ingress: Arc<dyn SampleIngress>,
    /// Generation captured before the first native item request.
    pub(super) generation: IngressGeneration,
    /// Exact association-local identities and all logical projections.
    pub(super) snapshot: Arc<PointSnapshot>,
    /// Bounded, nonblocking signal to the attempt's SDK supervisor.
    pub(super) reconnect: ReconnectHandle,
    /// Gateway-wide credit for actual temporary host observations.
    pub(super) staging: ByteBudget,
}

/// Complete aliases of one native observation. Declaration order retires every
/// envelope and shared backing before returning the associated byte credit.
struct CallbackBatch {
    /// All logical aliases are submitted in one atomic host admission.
    data: Vec<NorthwardData>,
    /// One shared physical backing, constructed only after byte admission.
    wire: Option<NGValue>,
    /// Last field: retained through host admission and destruction of all data.
    _lease: ByteLease,
}

impl CallbackBatch {
    /// Measure borrowed topology first, then construct the complete admitted batch.
    fn new(
        snapshot: &PointSnapshot,
        metas: &[PointMeta],
        budget: &ByteBudget,
        data: &DataValue,
        received: DateTime<Utc>,
    ) -> DriverResult<Self> {
        let exhausted = || DriverError::ResourceExhausted {
            resource: "OPC UA subscription projection bytes".into(),
        };
        let mut count = 0usize;
        let mut bytes = 0usize;
        for meta in metas {
            let device = snapshot.devices.get(&meta.device_id).ok_or_else(|| {
                DriverError::ConfigurationError("OPC UA callback device is absent".into())
            })?;
            if device.status != Status::Enabled {
                continue;
            }
            count = count.checked_add(1).ok_or_else(exhausted)?;
            bytes = bytes
                .checked_add(device.name.len())
                .and_then(|bytes| bytes.checked_add(mem::size_of::<PointSample>()))
                .and_then(|bytes| bytes.checked_add(arc_bytes(meta.point.key.len()).ok()?))
                .and_then(|bytes| bytes.checked_add(OpcUaCodec::sample_heap_bytes().ok()?))
                .ok_or_else(exhausted)?;
        }
        let native = if count == 0 || data.status.is_some_and(|status| status.is_bad()) {
            Ok(None)
        } else {
            data.value
                .as_ref()
                .map(NativeValue::try_from)
                .transpose()
                .and_then(|value| {
                    value
                        .map(|value| {
                            value.prepare(
                                metas
                                    .iter()
                                    .filter(|meta| {
                                        snapshot
                                            .devices
                                            .get(&meta.device_id)
                                            .is_some_and(|device| device.status == Status::Enabled)
                                    })
                                    .map(|meta| meta.point.wire_data_type()),
                            )
                        })
                        .transpose()
                })
        };
        let invalid = native.is_err();
        bytes = bytes
            .checked_add(
                Layout::array::<NorthwardData>(count)
                    .map_err(|_| exhausted())?
                    .size(),
            )
            .and_then(|bytes| {
                bytes.checked_add(match &native {
                    Ok(Some(value)) => value.heap_bytes().ok()?,
                    _ => 0,
                })
            })
            .ok_or_else(exhausted)?;
        let mut batch = Self {
            data: Vec::new(),
            wire: None,
            _lease: budget.reserve(bytes).ok_or_else(exhausted)?,
        };
        batch
            .data
            .try_reserve_exact(count)
            .map_err(|_| exhausted())?;
        if batch.data.capacity() != count {
            return Err(DriverError::ExecutionError(
                "OPC UA callback allocator changed its capacity contract".into(),
            ));
        }
        batch.wire = native.ok().flatten().map(NGValue::from);
        for meta in metas {
            let device = snapshot.devices.get(&meta.device_id).ok_or_else(|| {
                DriverError::ConfigurationError("OPC UA callback device is absent".into())
            })?;
            if device.status != Status::Enabled {
                continue;
            }
            let value = if invalid {
                Err(DriverError::ValidationError(
                    "OPC UA native value cannot be represented".into(),
                ))
            } else {
                batch
                    .wire
                    .as_ref()
                    .map(|value| {
                        NGValue::try_from(ScalarProjection {
                            value,
                            wire: meta.point.wire_data_type(),
                            logical: meta.point.logical_data_type(),
                            transform: meta.point.transform(),
                        })
                    })
                    .transpose()
            };
            let mut samples = Vec::new();
            samples.try_reserve_exact(1).map_err(|_| exhausted())?;
            if samples.capacity() != 1 {
                return Err(DriverError::ExecutionError(
                    "OPC UA sample allocator changed its capacity contract".into(),
                ));
            }
            samples.push(OpcUaCodec::point_sample(
                meta.point.id,
                Arc::from(meta.point.key.as_str()),
                value,
                data,
                received,
            ));
            batch.data.push(match meta.point.r#type {
                DataPointType::Telemetry => NorthwardData::Telemetry(TelemetryData::new_with_ts(
                    meta.device_id,
                    device.name.clone(),
                    received,
                    samples,
                )),
                DataPointType::Attribute => {
                    NorthwardData::Attributes(AttributeData::new_client_attributes_with_ts(
                        meta.device_id,
                        device.name.clone(),
                        received,
                        samples,
                    ))
                }
            });
        }
        Ok(batch)
    }
}

impl CallbackSource {
    /// Withdraw known lost state immediately, then rebuild a full latest-value
    /// baseline. Failed withdrawal retains the original SDK shutdown obligation.
    fn recover(&self, reason: &'static str) {
        if self.ingress.generation().ok() != Some(self.generation) {
            return;
        }
        if let Err(error) = self.ingress.retire_generation(self.generation) {
            tracing::error!(%error, "OPC UA source withdrawal is unconfirmed");
        }
        self.reconnect.try_request_reconnect(reason);
    }
}

impl<'a> SubscriptionPlan<'a> {
    /// Check the entire topology before creating any remote subscription.
    pub(super) fn new(
        snapshot: &'a PointSnapshot,
        capacity: &SubscriptionCapacity,
        configured_batch: usize,
    ) -> DriverResult<Self> {
        let count = snapshot.node_to_meta.len();
        if let Some(limit) = capacity.max_monitored_items {
            if count > limit as usize {
                return Err(DriverError::ConfigurationError(format!(
                    "OPC UA requires {count} monitored items, exceeding MaxMonitoredItems {limit}",
                )));
            }
        }
        let per_subscription = capacity
            .max_monitored_items_per_subscription
            .filter(|value| *value > 0)
            .map(|value| value as usize)
            .unwrap_or(count.max(1));
        let subscriptions = count.div_ceil(per_subscription);
        for (name, limit) in [
            (
                "MaxSubscriptionsPerSession",
                capacity.max_subscriptions_per_session,
            ),
            ("MaxSubscriptions", capacity.max_subscriptions),
        ] {
            if let Some(limit) = limit {
                if subscriptions > limit as usize {
                    return Err(DriverError::ConfigurationError(format!(
                        "OPC UA requires {subscriptions} subscriptions, exceeding {name} {limit}",
                    )));
                }
            }
        }
        let per_call = capacity
            .max_monitored_items_per_call
            .filter(|limit| *limit > 0)
            .map_or(configured_batch.max(1), |limit| {
                configured_batch.max(1).min(limit as usize)
            });
        let nodes = snapshot.node_to_meta.keys().collect();
        Ok(Self {
            nodes,
            per_subscription,
            per_call,
        })
    }

    /// Retain native callbacks before item creation, because a legal first Publish
    /// may precede its CreateMonitoredItems response. Any incomplete registration
    /// fails this attempt; its exact native event-loop owner is subsequently joined.
    pub(super) async fn install(
        self,
        session: &Session,
        source: Arc<CallbackSource>,
        deadline: Instant,
    ) -> DriverResult<()> {
        for nodes in self.nodes.chunks(self.per_subscription) {
            let callback_budget = session
                .encoding_context()
                .read()
                .allocation_budget()
                .clone();
            let callback_source = Arc::clone(&source);
            let callbacks =
                SubscriptionCallback::build(DecodeScope::new(&callback_budget), move |scope| {
                    make_callbacks(scope, callback_source)
                })
                .map_err(|error| DriverError::ResourceExhausted {
                    resource: format!("OPC UA callback admission: {error}"),
                })?;
            let sid = session
                .create_subscription(
                    CreateSubscription::new(session).deadline(deadline),
                    callbacks,
                )
                .await
                .map_err(|status| {
                    DriverError::SessionError(
                        format!("OPC UA CreateSubscription failed: {status}",),
                    )
                })?;
            for chunk in nodes.chunks(self.per_call) {
                let budget = session
                    .encoding_context()
                    .read()
                    .allocation_budget()
                    .clone();
                let scope = DecodeScope::new(&budget);
                let admission_error = |error: OpcuaTypesError| DriverError::ResourceExhausted {
                    resource: format!("OPC UA monitored-item request admission: {error}"),
                };
                let mut requests = scope
                    .vector::<MonitoredItemCreateRequest>(chunk.len())
                    .map_err(admission_error)?;
                for node in chunk {
                    requests.push(MonitoredItemCreateRequest {
                        item_to_monitor: ReadValueId::new_value(
                            (*node).try_clone(&scope).map_err(admission_error)?,
                        ),
                        monitoring_mode: MonitoringMode::Reporting,
                        requested_parameters: MonitoringParameters {
                            client_handle: 0,
                            sampling_interval: 500.0,
                            queue_size: 1,
                            discard_oldest: true,
                            ..Default::default()
                        },
                    });
                }
                let requests = scope.finish(requests);
                let results = session
                    .create_monitored_items(
                        CreateMonitoredItems::new(sid, session)
                            .items_to_create(requests)
                            .timestamps_to_return(TimestampsToReturn::Both)
                            .deadline(deadline),
                    )
                    .await
                    .map_err(|status| {
                        DriverError::SessionError(format!(
                            "OPC UA CreateMonitoredItems failed for subscription {sid}: {status}",
                        ))
                    })?;
                if results.len() != chunk.len() {
                    return Err(DriverError::SessionError(
                        "OPC UA CreateMonitoredItems returned an incomplete result set".into(),
                    ));
                }
                for (node, created) in chunk.iter().zip(results.iter()) {
                    let status = created.result.status_code;
                    if !status.is_good() {
                        let kind = MonitoredItemFailureKind::from(status);
                        return Err(DriverError::SessionError(format!(
                            "OPC UA monitored item {node} rejected: {status} ({:#010x}; {})",
                            status.bits(),
                            kind.as_str(),
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

fn make_callbacks(
    scope: &DecodeScope,
    source: Arc<CallbackSource>,
) -> EncodingResult<SubscriptionCallbacks> {
    let status_source = Arc::clone(&source);
    SubscriptionCallbacks::new(
        scope,
        move |notification| {
            if !notification.status.is_good() {
                tracing::warn!(
                    status = notification.status.bits(),
                    "OPC UA subscription lost its baseline"
                );
                status_source.recover("opcua subscription status failure");
            }
        },
        move |dv: &DataValue, item: &MonitoredItem| {
            if source.ingress.generation().ok() != Some(source.generation) {
                return;
            }
            let node = &item.item_to_monitor().node_id;
            let Some(metas) = source.snapshot.node_to_meta.get(node) else {
                return;
            };
            let batch = match CallbackBatch::new(
                &source.snapshot,
                metas,
                &source.staging,
                dv,
                Utc::now(),
            ) {
                Ok(batch) => batch,
                Err(error) => {
                    tracing::warn!(%error, "OPC UA callback staging rejected");
                    source.recover("opcua callback staging rejected");
                    return;
                }
            };
            if !batch.data.is_empty() {
                if let Err(error) = source.ingress.accept(source.generation, &batch.data) {
                    tracing::warn!(%error, "OPC UA sample publication rejected");
                    source.recover("opcua latest-state admission rejected");
                }
            }
        },
        |_, _| {},
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only unique native identities participate in this topology-only admission test.
    fn snapshot() -> PointSnapshot {
        PointSnapshot {
            node_to_meta: [
                (NodeId::new(2, "First"), Vec::new()),
                (NodeId::new(2, "Second"), Vec::new()),
                (NodeId::new(2, "Third"), Vec::new()),
            ]
            .into(),
            ..PointSnapshot::default()
        }
    }

    #[test]
    fn insufficient_total_or_shard_capacity_never_truncates_the_topology() {
        let snapshot = snapshot();
        for capacity in [
            SubscriptionCapacity {
                max_monitored_items: Some(2),
                ..Default::default()
            },
            SubscriptionCapacity {
                max_monitored_items_per_subscription: Some(1),
                max_subscriptions_per_session: Some(2),
                ..Default::default()
            },
            SubscriptionCapacity {
                max_monitored_items_per_subscription: Some(1),
                max_subscriptions: Some(2),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                SubscriptionPlan::new(&snapshot, &capacity, 256),
                Err(DriverError::ConfigurationError(_))
            ));
        }
    }

    #[test]
    fn all_unique_nodes_survive_sharding_and_the_native_operation_limit() -> DriverResult<()> {
        let snapshot = snapshot();
        let capacity = SubscriptionCapacity {
            max_monitored_items: Some(3),
            max_monitored_items_per_subscription: Some(2),
            max_subscriptions_per_session: Some(2),
            max_monitored_items_per_call: Some(1),
            ..Default::default()
        };
        let plan = SubscriptionPlan::new(&snapshot, &capacity, 256)?;
        assert_eq!(plan.nodes.len(), 3);
        assert_eq!(
            plan.nodes
                .chunks(plan.per_subscription)
                .map(<[_]>::len)
                .collect::<Vec<_>>(),
            [2, 1]
        );
        assert!(plan
            .nodes
            .chunks(plan.per_call)
            .all(|chunk| chunk.len() == 1));
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/subscribe.rs"]
mod owner_tests;
