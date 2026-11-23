//! Coalesced metrics snapshots share the authenticated stream owner and ACK budget.
use super::common::{self, Batch, Connection, Event};
use crate::{
    streams::{
        traffic::{TrafficPeak, TrafficRefusal},
        Endpoint,
    },
    AppState,
};
use actix_web::{web, Error as ActixError, HttpRequest, HttpResponse};
use ng_gateway_core::{northward::manager::NGNorthwardManager, southward::NGSouthwardManager};
use ng_gateway_error::web::WebError;
use ng_gateway_models::{
    authentication::Permission,
    constants::SYSTEM_ADMIN_ROLE_CODE,
    enums::common::{EntityType, Operation},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Global,
    Channel,
    App,
    Device,
}
#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum ClientMessage {
    Subscribe {
        request_id: String,
        scope: Scope,
        id: Option<i32>,
        interval_ms: Option<u64>,
    },
    Unsubscribe {
        request_id: String,
        scope: Option<Scope>,
        id: Option<i32>,
    },
}
struct Subscription {
    request_id: String,
    interval: Duration,
    due: Instant,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a, T: Serialize> {
    r#type: &'static str,
    request_id: &'a str,
    scope: Scope,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i32>,
    ts: i64,
    data: &'a T,
}

pub async fn metrics_ws(
    req: HttpRequest,
    body: web::Payload,
    state: web::Data<Arc<AppState>>,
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
fn permission(scope: Scope, id: Option<i32>) -> Permission {
    let resource = match scope {
        Scope::Global => None,
        Scope::App => Some((EntityType::App, "app:read", "app")),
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
    southward: &NGSouthwardManager,
    northward: &NGNorthwardManager,
    scope: Scope,
    id: Option<i32>,
) -> Result<(), WebError> {
    if matches!(scope, Scope::Global) != id.is_none() || id.is_some_and(|value| value <= 0) {
        return Err(WebError::BadRequest(
            "Metrics scope and resource identity differ".into(),
        ));
    }
    connection.require_endpoint().await?;
    connection.require(&permission(scope, id)).await?;
    match (scope, id) {
        (Scope::App, Some(id)) if northward.get_app(id).is_none() => {
            Err(WebError::NotFound("Application".into()))
        }
        (Scope::Channel | Scope::Device, Some(id)) if southward.get_channel(id).is_none() => {
            Err(WebError::NotFound("Channel".into()))
        }
        _ => Ok(()),
    }
}
async fn run(connection: &mut Connection) -> Result<(), WebError> {
    let southward = connection
        .state
        .gateway
        .southward_manager()
        .downcast_arc::<NGSouthwardManager>()
        .map_err(|_| WebError::ServiceUnavailable)?;
    let northward = connection
        .state
        .gateway
        .northward_manager()
        .downcast_arc::<NGNorthwardManager>()
        .map_err(|_| WebError::ServiceUnavailable)?;
    let mut subscriptions: BTreeMap<(Scope, Option<i32>), Subscription> = BTreeMap::new();
    loop {
        match connection.event().await? {
            Event::Closed => return Ok(()),
            Event::PolicyChanged => {
                connection.require_endpoint().await?;
                for (scope, id) in subscriptions.keys() {
                    validate(connection, &southward, &northward, *scope, *id).await?;
                }
            }
            Event::Text(text) => {
                connection.require_endpoint().await?;
                let command: ClientMessage = serde_json::from_str(&text)
                    .map_err(|_| WebError::BadRequest("Invalid metrics request".into()))?;
                let (request_id, scope, id) = match command {
                    ClientMessage::Subscribe {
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
                        validate(connection, &southward, &northward, scope, id).await?;
                        subscriptions.insert(
                            (scope, id),
                            Subscription {
                                request_id: request_id.clone(),
                                interval: Duration::from_millis(
                                    interval_ms.unwrap_or(1000).clamp(200, 5000),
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
                    ClientMessage::Unsubscribe {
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
                connection.send(&serde_json::json!({"type":"subscribed","requestId":request_id,"scope":scope,"id":id})).await?;
            }
            Event::Tick => {
                if subscriptions.is_empty() || !connection.can_send_batch() {
                    continue;
                }
                let mut batch = connection.batch()?;
                for ((scope, id), subscription) in &mut subscriptions {
                    if subscription.due > Instant::now() {
                        continue;
                    }
                    validate(connection, &southward, &northward, *scope, *id).await?;
                    append_snapshot(
                        connection,
                        &southward,
                        &northward,
                        &mut batch,
                        *scope,
                        *id,
                        &subscription.request_id,
                    )
                    .await?;
                    subscription.due = Instant::now() + subscription.interval;
                }
                if !batch.is_empty() {
                    connection.send_batch(batch).await?;
                }
            }
        }
    }
}
async fn append_snapshot(
    connection: &Connection,
    southward: &NGSouthwardManager,
    northward: &NGNorthwardManager,
    batch: &mut Batch,
    scope: Scope,
    id: Option<i32>,
    request_id: &str,
) -> Result<(), WebError> {
    let ts = chrono::Utc::now().timestamp_millis();
    match (scope, id) {
        (Scope::Global, None) => batch.push(&Snapshot {
            r#type: "snapshot",
            request_id,
            scope,
            id,
            ts,
            data: &connection.state.gateway.get_snapshot().await,
        }),
        (Scope::Channel, Some(channel)) => {
            let data = southward
                .get_channel_snapshot(channel)
                .ok_or_else(|| WebError::NotFound("Channel".into()))?;
            batch.push(&Snapshot {
                r#type: "snapshot",
                request_id,
                scope,
                id,
                ts,
                data: &data,
            })
        }
        (Scope::App, Some(app)) => {
            let data = northward
                .get_app_snapshot(app)
                .await
                .ok_or_else(|| WebError::NotFound("Application".into()))?;
            batch.push(&Snapshot {
                r#type: "snapshot",
                request_id,
                scope,
                id,
                ts,
                data: &data,
            })
        }
        (Scope::Device, Some(channel)) => {
            let limit = connection.state.streams.limits.max_ws_snapshot_entries;
            let Some(rows) = southward.get_channel_device_snapshots(channel, limit) else {
                connection
                    .state
                    .streams
                    .traffic
                    .refuse(TrafficRefusal::SnapshotEntries);
                return Err(WebError::BadRequest(
                    "Metrics snapshot has too many device rows".into(),
                ));
            };
            #[derive(Serialize)]
            struct Rows {
                rows: Vec<ng_gateway_models::core::metrics::DeviceStatsSnapshot>,
            }
            let data = Rows { rows };
            connection
                .state
                .streams
                .traffic
                .observe(TrafficPeak::SnapshotEntries, data.rows.len());
            batch.push(&Snapshot {
                r#type: "snapshot",
                request_id,
                scope,
                id,
                ts,
                data: &data,
            })
        }
        _ => Err(WebError::BadRequest("Invalid metrics scope".into())),
    }
}
