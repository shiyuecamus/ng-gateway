//! Attempt-scoped subscription admission over one immutable namespace snapshot.

use super::capacity::SubscriptionCapacity;
use crate::types::{MonitoredItemFailureKind, PointSnapshot};
use crate::value_codec::{NativeValue, OpcUaCodec};
use chrono::Utc;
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
use opcua::{
    client::{
        services::{CreateMonitoredItems, CreateSubscription},
        MonitoredItem, Session, SubscriptionCallbacks,
    },
    types::{
        enums::MonitoringMode, DataValue, MonitoredItemCreateRequest, MonitoringParameters, NodeId,
        ReadValueId, TimestampsToReturn,
    },
};
use std::{sync::Arc, time::Instant};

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
struct CallbackSource {
    /// Host admission owner; callbacks cannot substitute a newer generation.
    ingress: Arc<dyn SampleIngress>,
    /// Generation captured before the first native item request.
    generation: IngressGeneration,
    /// Exact association-local identities and all logical projections.
    snapshot: Arc<PointSnapshot>,
    /// Bounded, nonblocking signal to the attempt's SDK supervisor.
    reconnect: ReconnectHandle,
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
        ingress: Arc<dyn SampleIngress>,
        generation: IngressGeneration,
        snapshot: Arc<PointSnapshot>,
        deadline: Instant,
        reconnect: ReconnectHandle,
    ) -> DriverResult<()> {
        let source = Arc::new(CallbackSource {
            ingress,
            generation,
            snapshot,
            reconnect,
        });
        for nodes in self.nodes.chunks(self.per_subscription) {
            let callbacks = make_callbacks(Arc::clone(&source));
            let sid = session
                .create_subscription(
                    CreateSubscription::new(session).deadline(deadline),
                    Box::new(callbacks),
                )
                .await
                .map_err(|status| {
                    DriverError::SessionError(
                        format!("OPC UA CreateSubscription failed: {status}",),
                    )
                })?;
            for chunk in nodes.chunks(self.per_call) {
                let requests = chunk
                    .iter()
                    .map(|node| MonitoredItemCreateRequest {
                        item_to_monitor: ReadValueId::new_value((*node).clone()),
                        monitoring_mode: MonitoringMode::Reporting,
                        requested_parameters: MonitoringParameters {
                            // The native session assigns unique nonzero handles and
                            // pre-registers them before polling the request writer.
                            client_handle: 0,
                            sampling_interval: 500.0,
                            queue_size: 1,
                            discard_oldest: true,
                            ..Default::default()
                        },
                    })
                    .collect();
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
                for (node, created) in chunk.iter().zip(results) {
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

fn make_callbacks(source: Arc<CallbackSource>) -> SubscriptionCallbacks {
    let status_source = Arc::clone(&source);
    SubscriptionCallbacks::new(
        move |notification| {
            if !notification.status.is_good() {
                tracing::warn!(
                    status = notification.status.bits(),
                    "OPC UA subscription lost its baseline"
                );
                status_source.recover("opcua subscription status failure");
            }
        },
        move |dv: DataValue, item: &MonitoredItem| {
            let ts = Utc::now();
            let snap = &source.snapshot;
            let node_id_ref = &item.item_to_monitor().node_id;
            let Some(metas) = snap.node_to_meta.get(node_id_ref) else {
                return;
            };
            let native = dv.value.as_ref().map(NativeValue::try_from).transpose();
            for meta in metas {
                let Some(dev_meta) = snap.devices.get(&meta.device_id) else {
                    continue;
                };
                if dev_meta.status != Status::Enabled {
                    continue;
                }
                let value = match &native {
                    Ok(Some(native)) => native
                        .project(
                            meta.point.wire_data_type(),
                            meta.point.logical_data_type(),
                            meta.point.transform(),
                        )
                        .map(Some),
                    Ok(None) => Ok(None),
                    Err(_) => Err(DriverError::ValidationError(
                        "OPC UA native value cannot be represented".into(),
                    )),
                };
                let sample = OpcUaCodec::point_sample(
                    meta.point.id,
                    Arc::<str>::from(meta.point.key.as_str()),
                    value,
                    &dv,
                    ts,
                );
                let data = match meta.point.r#type {
                    DataPointType::Telemetry => {
                        NorthwardData::Telemetry(TelemetryData::new_with_ts(
                            meta.device_id,
                            dev_meta.name.clone(),
                            ts,
                            vec![sample],
                        ))
                    }
                    DataPointType::Attribute => {
                        NorthwardData::Attributes(AttributeData::new_client_attributes_with_ts(
                            meta.device_id,
                            dev_meta.name.clone(),
                            ts,
                            vec![sample],
                        ))
                    }
                };
                if let Err(error) = source
                    .ingress
                    .accept(source.generation, std::slice::from_ref(&data))
                {
                    tracing::warn!(device_id = meta.device_id, error = %error, "OPC UA sample publication rejected");
                    source.recover("opcua latest-state admission rejected");
                    return;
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
