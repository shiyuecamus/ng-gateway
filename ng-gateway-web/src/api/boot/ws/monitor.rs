//! Authorized latest-state monitoring with one snapshot batch awaiting browser acceptance.
use super::common::{self, Connection, Event};
#[cfg(feature = "phase01-observation")]
use crate::snapshot_observation::{self, Reading};
use crate::{
    response::error::WebError,
    streams::{
        traffic::{TrafficPeak, TrafficRefusal},
        Endpoint,
    },
    ManagementServices,
};
use actix_web::{web, Error as ActixError, HttpRequest, HttpResponse};
use ng_gateway_contracts::management::monitor::{
    MonitorAttributes, MonitorDeviceView, MonitorRequest, MonitorResponse, MonitorSample,
};
use ng_gateway_domain::{
    authentication::Permission,
    enums::common::{EntityType, Operation},
    ports::monitor::{MonitorPoints, MonitorSnapshot, MonitorSnapshots},
};
use ng_gateway_models::sample::PointSample;
#[cfg(feature = "phase01-observation")]
use ng_gateway_models::value::NGValue;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Buffer},
};
use serde::{ser::SerializeMap, Serialize, Serializer};
use std::{alloc::Layout, collections::BTreeMap, io, ops::ControlFlow, sync::Arc};

struct CapturedPoint {
    key: Option<Arc<str>>,
    sample: PointSample,
}

struct PointMap<'a>(&'a [CapturedPoint]);

impl Serialize for PointMap<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for point in self.0 {
            let key = point
                .key
                .as_deref()
                .ok_or_else(|| serde::ser::Error::custom("snapshot point identity is missing"))?;
            let view = MonitorSample::try_from(&point.sample).map_err(serde::ser::Error::custom)?;
            map.serialize_entry(key, &view)?;
        }
        map.end()
    }
}

#[derive(Default)]
struct CapturedSnapshot {
    device_name: Option<Arc<str>>,
    telemetry: Buffer<CapturedPoint>,
    client: Buffer<CapturedPoint>,
    shared: Buffer<CapturedPoint>,
    server: Buffer<CapturedPoint>,
    last_update: Option<chrono::DateTime<chrono::Utc>>,
}

impl CapturedSnapshot {
    #[cfg(feature = "phase01-observation")]
    fn reading(&self, device: i32, aliases: &ByteLease) -> Option<Reading> {
        let point = self
            .telemetry
            .iter()
            .find(|point| point.key.as_deref() == Some("slow-sink-register"))?;
        let Some(NGValue::UInt16(value)) = point.sample.value.as_ref() else {
            return None;
        };
        let groups = [&self.telemetry, &self.client, &self.shared, &self.server];
        let clones = groups.iter().map(|group| group.len()).sum::<usize>();
        let capacity = groups.iter().map(|group| group.capacity()).sum::<usize>();
        Some(Reading {
            device,
            point: point.sample.point_id,
            value: *value,
            revision_ms: self.last_update?.timestamp_millis(),
            clones,
            cloned_bytes: clones * std::mem::size_of::<PointSample>(),
            retained_bytes: aliases.bytes() + capacity * std::mem::size_of::<CapturedPoint>(),
        })
    }

    fn read(
        source: &dyn MonitorSnapshots,
        device: i32,
        original: &ByteBudget,
    ) -> Result<BackingOwner<Self, ByteLease>, WebError> {
        let mut result = Err(WebError::ServiceUnavailable);
        source.inspect(device, &mut |view| {
            result = Self::capture(view, original).map_err(|_| WebError::TooManyRequests);
        });
        result
    }

    fn capture(
        view: Option<MonitorSnapshot<'_>>,
        original: &ByteBudget,
    ) -> io::Result<BackingOwner<Self, ByteLease>> {
        let mut aliases = ByteLease::new(original.clone());
        let Some(view) = view else {
            return Ok(BackingOwner::new(Self::default(), aliases));
        };
        let bytes = retained_text(view.device_name).ok_or(io::ErrorKind::OutOfMemory)?;
        if !aliases.grow(bytes) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let snapshot = Self {
            device_name: Some(Arc::clone(view.device_name)),
            telemetry: capture_points(view.telemetry, &mut aliases)?,
            client: capture_points(view.client_attributes, &mut aliases)?,
            shared: capture_points(view.shared_attributes, &mut aliases)?,
            server: capture_points(view.server_attributes, &mut aliases)?,
            last_update: Some(view.last_update),
        };
        Ok(BackingOwner::new(snapshot, aliases))
    }

    fn response<'a>(
        &'a self,
        request_id: &'a str,
        id: i32,
        channel_id: i32,
    ) -> MonitorResponse<'a, PointMap<'a>> {
        MonitorResponse::Snapshot {
            request_id,
            meta: MonitorDeviceView {
                id,
                channel_id,
                device_name: self.device_name.as_deref().unwrap_or_default(),
            },
            telemetry: PointMap(&self.telemetry),
            attributes: MonitorAttributes {
                client: PointMap(&self.client),
                shared: PointMap(&self.shared),
                server: PointMap(&self.server),
            },
            last_update: self.last_update,
        }
    }
}

fn retained_text(text: &str) -> Option<usize> {
    Layout::new::<[usize; 2]>()
        .extend(Layout::array::<u8>(text.len()).ok()?)
        .ok()
        .map(|(layout, _)| layout.pad_to_align().size())
}

fn capture_points(
    points: &dyn MonitorPoints,
    aliases: &mut ByteLease,
) -> io::Result<Buffer<CapturedPoint>> {
    let mut captured = Buffer::try_with_capacity(aliases.budget(), points.entry_count())?;
    let mut result = Ok(());
    points.visit(&mut |key, sample| {
        result = (|| {
            let bytes = sample
                .retained_heap_bytes()
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let extra = key
                .filter(|key| !Arc::ptr_eq(key, &sample.point_key))
                .map_or(Some(0), |key| retained_text(key))
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let owned = bytes.checked_add(extra).ok_or(io::ErrorKind::OutOfMemory)?;
            if !aliases.grow(owned) {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            captured.try_push_with(|| CapturedPoint {
                key: key.map(Arc::clone),
                sample: sample.clone(),
            })
        })();
        if result.is_err() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    result?;
    Ok(captured)
}

pub async fn monitor_ws(
    req: HttpRequest,
    body: web::Payload,
    state: web::Data<ManagementServices>,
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
    snapshots: &dyn MonitorSnapshots,
    devices: &BTreeMap<i32, i32>,
) -> Result<(), WebError> {
    let mut permissions = vec![Endpoint::Monitor.permission()];
    for (id, channel) in devices {
        if snapshots.device_channel_id(*id) != Some(*channel) {
            return Err(WebError::Conflict(
                "Subscribed device configuration changed; resubscribe".into(),
            ));
        }
        permissions.push(device_permission(*id));
    }
    connection.require(&Permission::All(permissions)).await
}

async fn run(connection: &mut Connection) -> Result<(), WebError> {
    let snapshots = Arc::clone(&connection.state.monitor_snapshots);
    let mut devices = BTreeMap::new();
    let mut request_id = String::new();
    #[cfg(feature = "phase01-observation")]
    let mut retained: Option<(i32, BackingOwner<CapturedSnapshot, ByteLease>)> = None;
    loop {
        match connection.event().await? {
            Event::Closed => return Ok(()),
            Event::PolicyChanged => validate(connection, snapshots.as_ref(), &devices).await?,
            Event::Text(text) => {
                connection.require_endpoint().await?;
                let command: MonitorRequest = serde_json::from_str(&text)
                    .map_err(|_| WebError::BadRequest("Invalid monitor request".into()))?;
                match command {
                    MonitorRequest::Subscribe {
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
                            let actual = snapshots
                                .device_channel_id(id)
                                .ok_or_else(|| WebError::NotFound("Device".into()))?;
                            if channel_id.is_some_and(|channel| channel != actual) {
                                return Err(WebError::Forbidden(
                                    "Device does not belong to the requested channel".into(),
                                ));
                            }
                            next.insert(id, actual);
                        }
                        validate(connection, snapshots.as_ref(), &next).await?;
                        devices = next;
                        connection
                            .state
                            .streams
                            .traffic
                            .observe(TrafficPeak::Subscriptions, devices.len());
                        #[cfg(feature = "phase01-observation")]
                        connection.record_subscription(&next_id);
                        request_id = next_id;
                    }
                    MonitorRequest::Unsubscribe {
                        request_id: next_id,
                    } => {
                        if next_id.len() > 128 {
                            return Err(WebError::BadRequest(
                                "Invalid monitor request identity".into(),
                            ));
                        }
                        devices.clear();
                        #[cfg(feature = "phase01-observation")]
                        if let Some((device, snapshot)) = retained.take() {
                            let original = snapshot.reading(device, snapshot.retained());
                            drop(snapshot);
                            if let Some(original) = original {
                                original.record(&request_id, "release");
                            }
                        }
                        request_id = next_id;
                    }
                }
                let device_ids = devices.keys().copied().collect::<Vec<_>>();
                connection
                    .send(&MonitorResponse::<()>::Subscribed {
                        request_id: &request_id,
                        device_ids: &device_ids,
                    })
                    .await?;
            }
            Event::Tick => {
                if devices.is_empty() || !connection.can_send_batch() {
                    continue;
                }
                validate(connection, snapshots.as_ref(), &devices).await?;
                let mut batch = connection.batch()?;
                for (id, channel) in &devices {
                    let snapshot = CapturedSnapshot::read(
                        snapshots.as_ref(),
                        *id,
                        &connection.snapshot_budget,
                    )?;
                    batch.push(&snapshot.response(&request_id, *id, *channel))?;
                    #[cfg(feature = "phase01-observation")]
                    if snapshot_observation::enabled() {
                        if let Some(reading) = snapshot.reading(*id, snapshot.retained()) {
                            reading.record(&request_id, "read");
                            if request_id == "phase01-0" {
                                if let Some((device, original)) = retained.as_ref() {
                                    if let Some(held) =
                                        original.reading(*device, original.retained())
                                    {
                                        held.record(&request_id, "held");
                                    }
                                } else {
                                    reading.record(&request_id, "hold");
                                    retained = Some((*id, snapshot));
                                }
                            }
                        }
                    }
                }
                connection.send_batch(batch).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use ng_gateway_domain::ports::monitor::{MonitorPointVisitor, MonitorSnapshotVisitor};
    use ng_gateway_models::value::NGValue;
    use std::{error::Error, sync::RwLock};

    #[derive(Default)]
    struct Points(Vec<(Arc<str>, PointSample)>);

    impl MonitorPoints for Points {
        fn entry_count(&self) -> usize {
            self.0.len()
        }

        fn visit(&self, visit: &mut MonitorPointVisitor<'_>) {
            for (key, sample) in &self.0 {
                if visit(Some(key), sample).is_break() {
                    break;
                }
            }
        }
    }

    struct Source {
        device_name: Arc<str>,
        points: RwLock<Points>,
    }

    impl MonitorSnapshots for Source {
        fn device_channel_id(&self, _: i32) -> Option<i32> {
            Some(1)
        }

        fn inspect(&self, _: i32, visit: &mut MonitorSnapshotVisitor<'_>) {
            let points = self.points.read().expect("fixture snapshot read guard");
            let empty = Points::default();
            visit(Some(MonitorSnapshot {
                device_name: &self.device_name,
                telemetry: &*points,
                client_attributes: &empty,
                shared_attributes: &empty,
                server_attributes: &empty,
                last_update: Utc::now(),
            }));
        }
    }

    #[test]
    fn encode_after_snapshot_read() -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(8192)?;
        let baseline = original.used_bytes();
        let source = Source {
            device_name: Arc::from("meter"),
            points: RwLock::new(Points(vec![(
                Arc::from("wire-key"),
                PointSample::observed(5, Arc::from("sample-key"), NGValue::UInt16(17), Utc::now()),
            )])),
        };
        let captured = CapturedSnapshot::read(&source, 1, &original)?;
        assert!(original.used_bytes() > baseline);
        {
            let mut next = source
                .points
                .try_write()
                .map_err(|error| io::Error::other(error.to_string()))?;
            next.0[0].1.value = Some(NGValue::UInt16(23));
        }
        let json = serde_json::to_value(captured.response("real-scope", 1, 1))?;
        assert_eq!(
            json.pointer("/telemetry/wire-key/value")
                .and_then(serde_json::Value::as_u64),
            Some(17)
        );
        assert_eq!(
            json.pointer("/telemetry/wire-key/point_key")
                .and_then(serde_json::Value::as_str),
            Some("sample-key")
        );
        drop(captured);
        assert_eq!(original.used_bytes(), baseline);

        let capacity = ByteBudget::try_new(ByteBudget::control_bytes()?)?;
        let before = capacity.used_bytes();
        assert!(matches!(
            CapturedSnapshot::read(&source, 1, &capacity),
            Err(WebError::TooManyRequests)
        ));
        assert_eq!(capacity.used_bytes(), before);
        Ok(())
    }
}
