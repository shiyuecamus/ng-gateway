//! Authorized latest-state monitoring with one snapshot batch awaiting browser acceptance.
use super::common::{self, Connection, Event};
use crate::{
    streams::{
        traffic::{TrafficPeak, TrafficRefusal},
        Endpoint,
    },
    AppState,
};
use actix_web::{web, Error as ActixError, HttpRequest, HttpResponse};
use ng_gateway_core::southward::{NGSouthwardManager, PointSnapshotEntry};
use ng_gateway_error::web::WebError;
use ng_gateway_models::{
    authentication::Permission,
    enums::common::{EntityType, Operation},
};
use serde::{ser::SerializeMap, Deserialize, Serialize, Serializer};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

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
        channel_id: Option<i32>,
        device_ids: Vec<i32>,
    },
    Unsubscribe {
        request_id: String,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceMeta<'a> {
    id: i32,
    channel_id: i32,
    device_name: &'a str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a> {
    r#type: &'static str,
    request_id: &'a str,
    meta: DeviceMeta<'a>,
    telemetry: PointMap<'a>,
    attributes: Attributes<'a>,
    last_update: Option<chrono::DateTime<chrono::Utc>>,
}
#[derive(Serialize)]
struct Attributes<'a> {
    client: PointMap<'a>,
    shared: PointMap<'a>,
    server: PointMap<'a>,
}
struct PointMap<'a> {
    keys: &'a HashMap<i32, Arc<str>>,
    points: &'a HashMap<i32, PointSnapshotEntry>,
}
impl Serialize for PointMap<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.points.len()))?;
        for (id, point) in self.points {
            let key = self
                .keys
                .get(id)
                .ok_or_else(|| serde::ser::Error::custom("snapshot point identity is missing"))?;
            map.serialize_entry(key.as_ref(), &point.sample)?;
        }
        map.end()
    }
}

pub async fn monitor_ws(
    req: HttpRequest,
    body: web::Payload,
    state: web::Data<Arc<AppState>>,
) -> Result<HttpResponse, ActixError> {
    common::upgrade(
        req,
        body,
        state,
        Endpoint::Monitor,
        |mut connection| async move {
            let result = run(&mut connection).await;
            common::conclude(connection, result).await;
        },
    )
    .await
}

fn device_permission(id: i32) -> Permission {
    Permission::Any(vec![
        Permission::operation(EntityType::Device, Operation::Read, "device:read"),
        Permission::Resource {
            resource: format!("DEVICE:{id}"),
            operation: "READ".into(),
        },
        Permission::Scope(format!("device:{id}:read")),
    ])
}

async fn validate(
    connection: &Connection,
    manager: &NGSouthwardManager,
    devices: &BTreeMap<i32, i32>,
) -> Result<(), WebError> {
    let mut permissions = vec![Endpoint::Monitor.permission()];
    for (id, channel) in devices {
        if manager.get_device_channel_id(*id) != Some(*channel) {
            return Err(WebError::Conflict(
                "Subscribed device configuration changed; resubscribe".into(),
            ));
        }
        permissions.push(device_permission(*id));
    }
    connection.require(&Permission::All(permissions)).await
}

async fn run(connection: &mut Connection) -> Result<(), WebError> {
    let manager = connection
        .state
        .gateway
        .southward_manager()
        .downcast_arc::<NGSouthwardManager>()
        .map_err(|_| WebError::ServiceUnavailable)?;
    let mut devices = BTreeMap::new();
    let mut request_id = String::new();
    loop {
        match connection.event().await? {
            Event::Closed => return Ok(()),
            Event::PolicyChanged => validate(connection, &manager, &devices).await?,
            Event::Text(text) => {
                connection.require_endpoint().await?;
                let command: ClientMessage = serde_json::from_str(&text)
                    .map_err(|_| WebError::BadRequest("Invalid monitor request".into()))?;
                match command {
                    ClientMessage::Subscribe {
                        request_id: next_id,
                        channel_id,
                        device_ids,
                    } => {
                        if next_id.is_empty() || next_id.len() > 128 || device_ids.is_empty() {
                            return Err(WebError::BadRequest(
                                "Monitor subscription exceeds its limit".into(),
                            ));
                        }
                        if device_ids.len() > connection.state.streams.limits.max_ws_subscriptions {
                            connection
                                .state
                                .streams
                                .traffic
                                .refuse(TrafficRefusal::Subscriptions);
                            return Err(WebError::BadRequest(
                                "Monitor subscription exceeds its limit".into(),
                            ));
                        }
                        let mut next = BTreeMap::new();
                        for id in device_ids {
                            let actual = manager
                                .get_device_channel_id(id)
                                .ok_or_else(|| WebError::NotFound("Device".into()))?;
                            if channel_id.is_some_and(|channel| channel != actual) {
                                return Err(WebError::Forbidden(
                                    "Device does not belong to the requested channel".into(),
                                ));
                            }
                            next.insert(id, actual);
                        }
                        validate(connection, &manager, &next).await?;
                        devices = next;
                        connection
                            .state
                            .streams
                            .traffic
                            .observe(TrafficPeak::Subscriptions, devices.len());
                        request_id = next_id;
                    }
                    ClientMessage::Unsubscribe {
                        request_id: next_id,
                    } => {
                        if next_id.len() > 128 {
                            return Err(WebError::BadRequest(
                                "Invalid monitor request identity".into(),
                            ));
                        }
                        devices.clear();
                        request_id = next_id;
                    }
                }
                connection.send(&serde_json::json!({"type":"subscribed","requestId":request_id,"deviceIds":devices.keys().collect::<Vec<_>>()})).await?;
            }
            Event::Tick => {
                if devices.is_empty() || !connection.can_send_batch() {
                    continue;
                }
                validate(connection, &manager, &devices).await?;
                let mut batch = connection.batch()?;
                for (id, channel) in &devices {
                    manager.inspect_device_snapshot(*id, |snapshot| {
                        let Some(snapshot) = snapshot else {
                            // Empty is an explicit baseline; it cannot leave a previous Current value.
                            return batch.push(&serde_json::json!({"type":"snapshot","requestId":request_id,"meta":{"id":id,"channelId":channel,"deviceName":""},"telemetry":{},"attributes":{"client":{},"shared":{},"server":{}},"lastUpdate":null}));
                        };
                        let point_map = |points| PointMap { keys: &snapshot.point_key_by_id, points };
                        batch.push(&Snapshot { r#type: "snapshot", request_id: &request_id,
                            meta: DeviceMeta { id: *id, channel_id: *channel, device_name: &snapshot.device_name },
                            telemetry: point_map(&snapshot.telemetry), attributes: Attributes { client: point_map(&snapshot.client_attributes), shared: point_map(&snapshot.shared_attributes), server: point_map(&snapshot.server_attributes) },
                            last_update: Some(snapshot.last_update) })
                    })?;
                }
                connection.send_batch(batch).await?;
            }
        }
    }
}
