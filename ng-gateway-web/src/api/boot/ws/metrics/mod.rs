//! Coalesced metrics snapshots share the authenticated stream owner and ACK budget.
use chrono::Utc;
use ng_gateway_contracts::management::{
    connection::{ApplicationState, StreamReceipt},
    metrics::{DecimalI64, MetricsPayload, MetricsRequest, MetricsResponse, MetricsScope},
};
use uuid::Uuid;
use web::{Data, Payload};
mod projection;

use self::projection::DeviceRows;
use super::common::{self, Batch, Connection, Event};
use crate::{
    response::error::WebError,
    streams::{
        traffic::{TrafficPeak, TrafficRefusal},
        Endpoint,
    },
    ManagementServices,
};
use actix_web::{web, Error as ActixError, HttpRequest, HttpResponse};
use ng_gateway_domain::{
    authentication::Permission,
    enums::common::{EntityType, Operation},
    ports::observation::ObservationBinding,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

struct Subscription {
    subscription_id: Uuid,
    request_id: String,
    interval: Duration,
    due: Instant,
}

pub async fn metrics_ws(
    req: HttpRequest,
    body: Payload,
    state: Data<ManagementServices>,
) -> Result<HttpResponse, ActixError> {
    common::upgrade(
        req,
        body,
        state,
        Endpoint::Metrics,
        |mut connection| async move {
            let result = run(&mut connection).await;
            common::conclude(connection, result).await;
        },
    )
    .await
}
fn permission(scope: MetricsScope, id: Option<i32>) -> Permission {
    let resource = match scope {
        MetricsScope::Global => None,
        MetricsScope::App => Some((EntityType::App, "app:read", "app")),
        _ => Some((EntityType::Channel, "channel:read", "channel")),
    };
    match (resource, id) {
        (Some((resource, scope, prefix)), Some(id)) => Permission::Any(vec![
            Permission::operation(resource, Operation::Read, scope),
            Permission::Resource {
                resource: format!("{resource}:{id}"),
                operation: "READ".into(),
            },
            Permission::Scope(format!("{prefix}:{id}:read")),
        ]),
        _ => Permission::Any(vec![
            Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
            Permission::Scope("metrics:global".into()),
        ]),
    }
}
async fn validate(
    connection: &Connection,
    scope: MetricsScope,
    id: Option<i32>,
) -> Result<(), WebError> {
    if matches!(scope, MetricsScope::Global) != id.is_none() || id.is_some_and(|value| value <= 0) {
        return Err(WebError::BadRequest(
            "Metrics scope and resource identity differ".into(),
        ));
    }
    connection.require_endpoint().await?;
    connection.require(&permission(scope, id)).await?;
    let metrics = connection.state.metrics.as_ref();
    match (scope, id) {
        (MetricsScope::App, Some(id)) if !metrics.has_app(id) => {
            Err(WebError::NotFound("Application".into()))
        }
        (MetricsScope::Channel | MetricsScope::Device, Some(id)) if !metrics.has_channel(id) => {
            Err(WebError::NotFound("Channel".into()))
        }
        _ => Ok(()),
    }
}
async fn run(connection: &mut Connection) -> Result<(), WebError> {
    let mut subscriptions: BTreeMap<(MetricsScope, Option<i32>), Subscription> = BTreeMap::new();
    let mut next = None;
    loop {
        match connection.event().await? {
            Event::Closed => return Ok(()),
            Event::Ack => {}
            Event::PolicyChanged => {
                connection.require_endpoint().await?;
                for (scope, id) in subscriptions.keys() {
                    validate(connection, *scope, *id).await?;
                }
            }
            Event::Selection(command) => {
                connection.require_endpoint().await?;
                connection.discard_inflight();
                let subscription_id = Uuid::new_v4();
                let (request_id, scope, id) = match command {
                    MetricsRequest::Subscribe {
                        request_id,
                        scope,
                        id,
                        interval_ms,
                    } => {
                        if request_id.is_empty() || request_id.len() > 128 {
                            return Err(WebError::BadRequest(
                                "Invalid subscription identity".into(),
                            ));
                        }
                        if !subscriptions.contains_key(&(scope, id))
                            && subscriptions.len()
                                >= connection.state.streams.limits.max_ws_subscriptions
                        {
                            connection
                                .state
                                .streams
                                .traffic
                                .refuse(TrafficRefusal::Subscriptions);
                            return Err(WebError::TooManyRequests);
                        }
                        validate(connection, scope, id).await?;
                        subscriptions.insert(
                            (scope, id),
                            Subscription {
                                subscription_id,
                                request_id: request_id.clone(),
                                interval: Duration::from_millis(
                                    interval_ms.map_or(1000, |value| value.0).clamp(200, 5000),
                                ),
                                due: Instant::now(),
                            },
                        );
                        connection
                            .state
                            .streams
                            .traffic
                            .observe(TrafficPeak::Subscriptions, subscriptions.len());
                        (request_id, Some(scope), id)
                    }
                    MetricsRequest::Unsubscribe {
                        request_id,
                        scope,
                        id,
                    } => {
                        if request_id.len() > 128 {
                            return Err(WebError::BadRequest(
                                "Invalid subscription identity".into(),
                            ));
                        }
                        if let Some(scope) = scope {
                            subscriptions.remove(&(scope, id));
                        } else {
                            subscriptions.clear();
                        }
                        (request_id, scope, id)
                    }
                };
                connection
                    .send(&MetricsResponse::<()>::Subscribed {
                        subscription_id,
                        request_id: &request_id,
                        scope,
                        id,
                    })
                    .await?;
            }
            Event::Tick => {
                if subscriptions.is_empty() || !connection.can_send_batch() {
                    continue;
                }
                let policy_generation = connection.current_policy_generation()?;
                let mut sources = Vec::new();
                let mut apps = Vec::new();
                let mut batch = connection.batch()?;
                let now = Instant::now();
                let mut included = Vec::new();
                let start = next
                    .and_then(|key| subscriptions.keys().position(|item| *item == key))
                    .unwrap_or(0);
                let mut resume = None;
                for (key @ (scope, id), subscription) in subscriptions
                    .iter()
                    .skip(start)
                    .chain(subscriptions.iter().take(start))
                {
                    if subscription.due > now {
                        continue;
                    }
                    let source_count = sources.len();
                    let app_count = apps.len();
                    if let (MetricsScope::Channel | MetricsScope::Device, Some(channel)) =
                        (*scope, *id)
                    {
                        let generation = connection
                            .state
                            .runtime_observation
                            .channel_generation(channel)
                            .ok_or_else(|| WebError::NotFound("Channel".into()))?;
                        sources.push(ObservationBinding::Channel {
                            id: channel,
                            generation,
                        });
                    }
                    if let (MetricsScope::App, Some(id)) = (*scope, *id) {
                        let instance = connection
                            .state
                            .metrics
                            .app_incarnation(id)
                            .ok_or_else(|| WebError::NotFound("Application".into()))?;
                        apps.push((id, instance));
                    }
                    validate(connection, *scope, *id).await?;
                    if !append_snapshot(connection, &mut batch, *scope, *id, subscription).await? {
                        sources.truncate(source_count);
                        apps.truncate(app_count);
                        resume = Some(*key);
                        break;
                    }
                    included.push(*key);
                }
                if !batch.is_empty()
                    && connection
                        .send_batch(batch, policy_generation, sources, apps)
                        .await?
                {
                    // If no item overflowed, start just after the last sender.
                    // A timer firing a fraction early must not reset the round to key zero.
                    next = resume.or_else(|| {
                        included
                            .last()
                            .and_then(|last| subscriptions.keys().find(|key| *key > last).copied())
                    });
                    for key in included {
                        let subscription = subscriptions
                            .get_mut(&key)
                            .ok_or(WebError::ServiceUnavailable)?;
                        subscription.due = now + subscription.interval;
                    }
                }
            }
        }
    }
}
async fn append_snapshot(
    connection: &Connection,
    batch: &mut Batch,
    scope: MetricsScope,
    id: Option<i32>,
    subscription: &Subscription,
) -> Result<bool, WebError> {
    let transfer_id = Uuid::new_v4();
    let receipt = StreamReceipt {
        transfer_id,
        part: 0,
        state: ApplicationState::Applied,
    };
    let subscription_id = subscription.subscription_id;
    let request_id = &subscription.request_id;
    let ts = DecimalI64(Utc::now().timestamp_millis());
    let metrics = connection.state.metrics.as_ref();
    let payload: MetricsPayload<DeviceRows<'_>> = match (scope, id) {
        (MetricsScope::Global, None) => MetricsPayload::Global {
            data: projection::gateway(metrics.gateway_snapshot().await),
        },
        (MetricsScope::Channel, Some(channel)) => {
            let data = metrics
                .channel_snapshot(channel)
                .ok_or_else(|| WebError::NotFound("Channel".into()))?;
            MetricsPayload::Channel {
                id: channel,
                data: projection::channel(data),
            }
        }
        (MetricsScope::App, Some(app)) => {
            let data = metrics
                .app_snapshot(app)
                .ok_or_else(|| WebError::NotFound("Application".into()))?;
            MetricsPayload::App {
                id: app,
                data: projection::app(data),
            }
        }
        (MetricsScope::Device, Some(channel)) => {
            let limit = connection.state.streams.limits.max_ws_snapshot_entries;
            let Some(rows) = metrics.device_snapshots(channel, limit) else {
                connection
                    .state
                    .streams
                    .traffic
                    .refuse(TrafficRefusal::SnapshotEntries);
                return Err(WebError::BadRequest(
                    "Metrics snapshot has too many device rows".into(),
                ));
            };
            connection
                .state
                .streams
                .traffic
                .observe(TrafficPeak::SnapshotEntries, rows.len());
            return batch.try_push_snapshot(
                &MetricsResponse::Snapshot {
                    transfer_id,
                    subscription_id,
                    request_id,
                    ts,
                    payload: &MetricsPayload::Device {
                        id: channel,
                        data: DeviceRows { rows: &rows },
                    },
                },
                receipt,
            );
        }
        _ => return Err(WebError::BadRequest("Invalid metrics scope".into())),
    };
    batch.try_push_snapshot(
        &MetricsResponse::Snapshot {
            transfer_id,
            subscription_id,
            request_id,
            ts,
            payload: &payload,
        },
        receipt,
    )
}
