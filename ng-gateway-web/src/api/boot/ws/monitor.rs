//! Authorized latest-state and multi-version delta monitoring over `RuntimeObservationPort`
//! with shared effective-permission body caching and ACK-gated cursor advancement.

use super::{
    common::{self, Connection, Event},
    shared_cache::{SharedWsBodyCache, SharedWsBodyKey, SubscriberGuard},
};
#[cfg(ng_measurement)]
use crate::snapshot_observation::{self, RetainedReader};
use crate::{
    response::error::WebError,
    streams::{
        traffic::{TrafficPeak, TrafficRefusal},
        Endpoint,
    },
    ManagementServices,
};
use actix_web::{web, Error as ActixError, HttpRequest, HttpResponse};
use chrono::{DateTime, Utc};
use ng_gateway_contracts::management::{
    connection::DecimalU64,
    monitor::{
        MonitorAttributes, MonitorDeviceView, MonitorRemovedAttributes, MonitorRequest,
        MonitorResponse, MonitorSample,
    },
};
use ng_gateway_domain::{
    authentication::{EffectivePermissionProjection, Permission},
    enums::common::{EntityType, Operation},
    ports::observation::{
        DeviceObservation, ObservationBinding, ObservationCursor, ObservedDeviceState,
        RuntimeObservationPort,
    },
};
use ng_gateway_models::key::SnapshotScope;
use serde::{
    ser::{Error as SerializeError, SerializeMap},
    Serialize, Serializer,
};
use std::{
    collections::BTreeMap,
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    ops::ControlFlow,
    sync::Arc,
};
use web::{Data, Payload};

/// Wire contract format version folded into [`SharedWsBodyKey`].
const MONITOR_FORMAT_VERSION: u16 = 2;

/// Borrowed point map serializer reading directly from a detached immutable [`ObservedDeviceState`]
/// outside any southward collection critical section (zero lock-held cloning, delivery.15).
struct ObservedScopeMap<'a> {
    state: &'a dyn ObservedDeviceState,
    scope: SnapshotScope,
}

impl Serialize for ObservedScopeMap<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.state.scope_count(self.scope)))?;
        let mut first_error: Option<S::Error> = None;
        self.state.visit_scope(self.scope, &mut |key, sample| {
            let view = match MonitorSample::try_from(sample) {
                Ok(view) => view,
                Err(error) => {
                    first_error = Some(SerializeError::custom(error));
                    return ControlFlow::Break(());
                }
            };
            if let Err(error) = map.serialize_entry(key.as_ref(), &view) {
                first_error = Some(error);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        if let Some(error) = first_error {
            return Err(error);
        }
        map.end()
    }
}

/// Shared inner JSON object for `MonitorResponse::Snapshot` (omits per-connection `type` and `request_id`).
#[derive(Serialize)]
struct SharedSnapshotBody<'a> {
    activation_generation: DecimalU64,
    version: DecimalU64,
    meta: MonitorDeviceView<'a>,
    telemetry: ObservedScopeMap<'a>,
    attributes: MonitorAttributes<ObservedScopeMap<'a>>,
    last_update: Option<DateTime<Utc>>,
}

/// Shared inner JSON object for `MonitorResponse::Delta` (omits per-connection `type` and `request_id`).
#[derive(Serialize)]
struct SharedDeltaBody<'a> {
    activation_generation: DecimalU64,
    base_version: DecimalU64,
    version: DecimalU64,
    meta: MonitorDeviceView<'a>,
    telemetry_upserts: ObservedScopeMap<'a>,
    attributes_upserts: MonitorAttributes<ObservedScopeMap<'a>>,
    removed_telemetry: &'a [&'a str],
    removed_attributes: MonitorRemovedAttributes<'a>,
    last_update: Option<DateTime<Utc>>,
}

/// Encode a shared snapshot or delta JSON body outside any state or cache lock.
pub(super) fn encode_shared_body(
    output: &mut dyn Write,
    state: &dyn ObservedDeviceState,
    base_version: Option<u64>,
) -> StdResult<()> {
    let meta = MonitorDeviceView {
        id: state.device_id(),
        channel_id: state.channel_id(),
        device_name: state.device_name(),
    };
    let telemetry = ObservedScopeMap {
        state,
        scope: SnapshotScope::Telemetry,
    };
    let attributes = MonitorAttributes {
        client: ObservedScopeMap {
            state,
            scope: SnapshotScope::ClientAttribute,
        },
        shared: ObservedScopeMap {
            state,
            scope: SnapshotScope::SharedAttribute,
        },
        server: ObservedScopeMap {
            state,
            scope: SnapshotScope::ServerAttribute,
        },
    };
    let serialized = match base_version {
        None => serde_json::to_writer(
            output,
            &SharedSnapshotBody {
                activation_generation: DecimalU64(state.activation_generation()),
                version: DecimalU64(state.version()),
                meta,
                telemetry,
                attributes,
                last_update: state.last_update(),
            },
        ),
        Some(base) => serde_json::to_writer(
            output,
            &SharedDeltaBody {
                activation_generation: DecimalU64(state.activation_generation()),
                base_version: DecimalU64(base),
                version: DecimalU64(state.version()),
                meta,
                telemetry_upserts: telemetry,
                attributes_upserts: attributes,
                removed_telemetry: &[],
                removed_attributes: MonitorRemovedAttributes {
                    client: &[],
                    shared: &[],
                    server: &[],
                },
                last_update: state.last_update(),
            },
        ),
    };
    serialized.map_err(Into::into)
}

/// Per-device subscription state owned exclusively by one WebSocket connection.
struct DeviceSubscription {
    channel_id: i32,
    /// Last `(activation_generation, version)` confirmed by browser ACK (never advanced on send!).
    acked: Option<ObservationCursor>,
    /// Pre-built device authorization permission for lock-free per-tick projection checks.
    permission: Permission,
}

/// Upgrade an authenticated WebSocket request to the monitor stream.
pub async fn monitor_ws(
    req: HttpRequest,
    body: Payload,
    state: Data<ManagementServices>,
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

/// Build the combined endpoint + device permission used for effective projection caching.
fn combined_device_permission(id: i32) -> Permission {
    Permission::All(vec![Endpoint::Monitor.permission(), device_permission(id)])
}

/// Validate topology identity and lock-free effective authorization for all subscribed devices.
///
/// Returns each device's [`EffectivePermissionProjection`] evaluated against the single immutable
/// published policy snapshot (zero mutex locks, zero DB I/O).
async fn validate_initial_and_project(
    connection: &Connection,
    observation: &dyn RuntimeObservationPort,
    devices: &BTreeMap<i32, DeviceSubscription>,
) -> Result<Vec<(i32, EffectivePermissionProjection)>, WebError> {
    // Ensure policy snapshot is warm at least once on subscribe.
    connection.require_endpoint().await?;
    validate_lock_free(connection, observation, devices)
}

/// Lock-free hot-path validation returning per-device effective permission projections.
fn validate_lock_free(
    connection: &Connection,
    observation: &dyn RuntimeObservationPort,
    devices: &BTreeMap<i32, DeviceSubscription>,
) -> Result<Vec<(i32, EffectivePermissionProjection)>, WebError> {
    let mut projections = Vec::with_capacity(devices.len());
    for (&id, sub) in devices {
        if observation.device_channel_id(id) != Some(sub.channel_id) {
            return Err(WebError::Conflict(
                "Subscribed device configuration changed; resubscribe".into(),
            ));
        }
        let projection = connection.effective_projection(&sub.permission)?;
        projections.push((id, projection));
    }
    Ok(projections)
}

async fn run(connection: &mut Connection) -> Result<(), WebError> {
    let observation = Arc::clone(&connection.state.runtime_observation);
    let body_cache: Arc<SharedWsBodyCache> = Arc::clone(&connection.state.monitor_body_cache);
    let mut devices: BTreeMap<i32, DeviceSubscription> = BTreeMap::new();
    let mut projections = Vec::new();
    let mut request_id = String::new();
    #[cfg(ng_measurement)]
    let mut retained: Option<RetainedReader> = None;
    // Active subscriber guard registered only while `devices` is non-empty.
    let mut _subscriber_guard: Option<SubscriberGuard> = None;
    // Pending cursors for the one unacknowledged inflight batch `(sequence, [(device_id, cursor)])`.
    let mut inflight_cursors: Option<(u64, Vec<(i32, ObservationCursor)>)> = None;

    loop {
        match connection.event().await? {
            Event::Closed => return Ok(()),
            Event::Ack(sequence) => {
                // Advance per-device ACKed cursor ONLY when the exact inflight batch is confirmed.
                if let Some((expected, updates)) = inflight_cursors.take() {
                    if expected == sequence {
                        for (device_id, cursor) in updates {
                            if let Some(sub) = devices.get_mut(&device_id) {
                                sub.acked = Some(cursor);
                            }
                        }
                    }
                }
            }
            Event::PolicyChanged => {
                let current_gen = connection.current_policy_generation()?;
                body_cache.invalidate_for_policy_generation(current_gen);
                if devices.is_empty() {
                    connection.effective_projection(&Endpoint::Monitor.permission())?;
                } else {
                    projections = validate_lock_free(connection, observation.as_ref(), &devices)?;
                }
            }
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
                            let actual = observation
                                .device_channel_id(id)
                                .ok_or_else(|| WebError::NotFound("Device".into()))?;
                            if channel_id.is_some_and(|channel| channel != actual) {
                                return Err(WebError::Forbidden(
                                    "Device does not belong to the requested channel".into(),
                                ));
                            }
                            next.insert(
                                id,
                                DeviceSubscription {
                                    channel_id: actual,
                                    acked: None,
                                    permission: combined_device_permission(id),
                                },
                            );
                        }
                        projections =
                            validate_initial_and_project(connection, observation.as_ref(), &next)
                                .await?;
                        devices = next;
                        // Fresh subscription invalidates any previous inflight cursor promotion.
                        inflight_cursors = None;
                        if _subscriber_guard.is_none() {
                            _subscriber_guard = Some(body_cache.register_subscriber());
                        }
                        connection
                            .state
                            .streams
                            .traffic
                            .observe(TrafficPeak::Subscriptions, devices.len());
                        #[cfg(ng_measurement)]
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
                        projections.clear();
                        inflight_cursors = None;
                        // Immediately retire subscriber registration so idle cache drops to 0 bytes.
                        _subscriber_guard = None;
                        #[cfg(ng_measurement)]
                        snapshot_observation::release(&mut retained, &request_id);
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
                let policy_gen = connection.current_policy_generation()?;
                if projections
                    .iter()
                    .any(|(_, p)| p.policy_generation != policy_gen)
                {
                    projections = validate_lock_free(connection, observation.as_ref(), &devices)?;
                    if projections
                        .iter()
                        .any(|(_, p)| p.policy_generation != policy_gen)
                    {
                        continue;
                    }
                }
                let mut batch = connection.batch()?;
                let mut pending_updates: Vec<(i32, ObservationCursor)> =
                    Vec::with_capacity(devices.len());
                let mut sources = Vec::with_capacity(devices.len());

                for (id, projection) in &projections {
                    let Some(sub) = devices.get(id) else {
                        continue;
                    };
                    #[cfg(not(ng_measurement))]
                    let observed = observation.observe_device(*id, sub.acked);
                    #[cfg(ng_measurement)]
                    let (observed, read_cost) = snapshot_observation::measure(|| {
                        observation.observe_device(*id, sub.acked)
                    });
                    let Some(observed) = observed else {
                        return Err(WebError::Conflict(
                            "Subscribed device is no longer installed; resubscribe".into(),
                        ));
                    };
                    let (kind, base_version, state) = match observed {
                        DeviceObservation::Unchanged => continue,
                        DeviceObservation::Snapshot(state) => ("snapshot", None, state),
                        DeviceObservation::Delta {
                            base_version,
                            state,
                        } => ("delta", Some(base_version), state),
                    };

                    if state.channel_id() != sub.channel_id {
                        return Err(WebError::Conflict(
                            "Subscribed device configuration changed; resubscribe".into(),
                        ));
                    }
                    sources.push(ObservationBinding::Device {
                        id: *id,
                        generation: state.activation_generation(),
                    });

                    let cache_key = SharedWsBodyKey {
                        cache_projection_key: projection.cache_projection_key,
                        policy_generation: projection.policy_generation,
                        activation_generation: state.activation_generation(),
                        device_id: *id,
                        base_version,
                        version: state.version(),
                        format_version: MONITOR_FORMAT_VERSION,
                    };
                    let shared_body = body_cache
                        .get_or_encode(cache_key, batch.remaining_bytes(), |out| {
                            encode_shared_body(out, state.as_ref(), base_version)
                        })
                        .await
                        .map_err(|error| match error.kind() {
                            StdErrorKind::FileTooLarge => WebError::PayloadTooLarge,
                            StdErrorKind::PermissionDenied => {
                                WebError::Forbidden("Monitor policy changed".into())
                            }
                            StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock => {
                                WebError::TooManyRequests
                            }
                            _ => WebError::from(error),
                        })?;

                    batch.push_shared_monitor_item(kind, &request_id, shared_body.as_str())?;
                    pending_updates.push((
                        *id,
                        ObservationCursor {
                            activation_generation: state.activation_generation(),
                            version: state.version(),
                        },
                    ));
                    #[cfg(ng_measurement)]
                    snapshot_observation::observe(
                        &mut retained,
                        &request_id,
                        *id,
                        state,
                        read_cost,
                    );
                }

                if batch.is_empty() {
                    continue;
                }

                let batch_sequence = batch.sequence();
                if connection
                    .send_batch(batch, policy_gen, &sources, &[])
                    .await?
                {
                    inflight_cursors = Some((batch_sequence, pending_updates));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use ng_gateway_domain::ports::observation::ObservedSampleVisitor;
    use ng_gateway_models::{sample::PointSample, value::NGValue};
    use ng_gateway_runtime::admission::ByteBudget;
    use serde_json::Value;
    use std::{error::Error, sync::RwLock};

    struct FixtureDeviceState {
        device_id: i32,
        channel_id: i32,
        device_name: Arc<str>,
        activation_generation: u64,
        version: u64,
        last_update: Option<DateTime<Utc>>,
        telemetry: Vec<(Arc<str>, PointSample)>,
    }

    impl ObservedDeviceState for FixtureDeviceState {
        fn device_id(&self) -> i32 {
            self.device_id
        }

        fn channel_id(&self) -> i32 {
            self.channel_id
        }

        fn device_name(&self) -> &str {
            self.device_name.as_ref()
        }

        fn activation_generation(&self) -> u64 {
            self.activation_generation
        }

        fn version(&self) -> u64 {
            self.version
        }

        fn last_update(&self) -> Option<DateTime<Utc>> {
            self.last_update
        }

        fn version_header_bytes(&self) -> Option<usize> {
            None
        }

        fn scope_count(&self, scope: SnapshotScope) -> usize {
            if scope == SnapshotScope::Telemetry {
                self.telemetry.len()
            } else {
                0
            }
        }

        fn visit_scope(&self, scope: SnapshotScope, visit: &mut ObservedSampleVisitor<'_>) {
            if scope != SnapshotScope::Telemetry {
                return;
            }
            for (key, sample) in &self.telemetry {
                if visit(key, sample).is_break() {
                    break;
                }
            }
        }
    }

    /// Assembling a per-connection batch item from `SharedSnapshotBody` / `SharedDeltaBody`
    /// must match `MonitorResponse::Snapshot` / `MonitorResponse::Delta` JSON identically, and
    /// encoding must operate on immutable handles detached from subsequent state mutations.
    #[tokio::test]
    async fn shared_monitor_body_matches_contract_and_encodes_detached_immutable_state(
    ) -> Result<(), Box<dyn Error>> {
        let now = DateTime::from_timestamp_millis(1_700_000_000_000).ok_or("ts")?;
        let live_value = RwLock::new(17u16);
        let sample = PointSample::observed(
            5,
            Arc::from("sample-key"),
            NGValue::UInt16(*live_value.read().map_err(|_| "poison")?),
            now,
        );
        let state = Arc::new(FixtureDeviceState {
            device_id: 7,
            channel_id: 3,
            device_name: Arc::from("meter"),
            activation_generation: 2,
            version: 12,
            last_update: Some(now),
            telemetry: vec![(Arc::from("wire-key"), sample.clone())],
        });
        // Mutating live state after obtaining the immutable observation must not affect encoding.
        *live_value.write().map_err(|_| "poison")? = 23;

        let mut raw = Vec::new();
        encode_shared_body(&mut raw, state.as_ref(), None)?;
        let snapshot_shared = String::from_utf8(raw)?;
        let assembled_snapshot = format!(
            "{{\"type\":\"snapshot\",\"request_id\":\"req-1\",{}",
            snapshot_shared.strip_prefix('{').ok_or("missing brace")?
        );
        let expected_snapshot = serde_json::to_value(MonitorResponse::Snapshot {
            request_id: "req-1",
            activation_generation: DecimalU64(2),
            version: DecimalU64(12),
            meta: MonitorDeviceView {
                id: 7,
                channel_id: 3,
                device_name: "meter",
            },
            telemetry: BTreeMap::from([("wire-key", MonitorSample::try_from(&sample)?)]),
            attributes: MonitorAttributes {
                client: BTreeMap::new(),
                shared: BTreeMap::new(),
                server: BTreeMap::new(),
            },
            last_update: Some(now),
        })?;
        assert_eq!(
            serde_json::from_str::<Value>(&assembled_snapshot)?,
            expected_snapshot
        );

        let mut raw = Vec::new();
        encode_shared_body(&mut raw, state.as_ref(), Some(10))?;
        let delta_shared = String::from_utf8(raw)?;
        let assembled_delta = format!(
            "{{\"type\":\"delta\",\"request_id\":\"req-2\",{}",
            delta_shared.strip_prefix('{').ok_or("missing brace")?
        );
        let expected_delta = serde_json::to_value(MonitorResponse::Delta {
            request_id: "req-2",
            activation_generation: DecimalU64(2),
            base_version: DecimalU64(10),
            version: DecimalU64(12),
            meta: MonitorDeviceView {
                id: 7,
                channel_id: 3,
                device_name: "meter",
            },
            telemetry_upserts: BTreeMap::from([("wire-key", MonitorSample::try_from(&sample)?)]),
            attributes_upserts: MonitorAttributes {
                client: BTreeMap::new(),
                shared: BTreeMap::new(),
                server: BTreeMap::new(),
            },
            removed_telemetry: &[],
            removed_attributes: MonitorRemovedAttributes {
                client: &[],
                shared: &[],
                server: &[],
            },
            last_update: Some(now),
        })?;
        assert_eq!(
            serde_json::from_str::<Value>(&assembled_delta)?,
            expected_delta
        );

        // Verify zero-subscriber cache does not retain bytes after encoding.
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 128 * 1024)?);
        let baseline = budget.used_bytes();
        let key = SharedWsBodyKey {
            cache_projection_key: [9u8; 32],
            policy_generation: 4_i64.try_into()?,
            activation_generation: 2,
            device_id: 7,
            base_version: Some(10),
            version: 12,
            format_version: MONITOR_FORMAT_VERSION,
        };
        let encoded = cache
            .get_or_encode(key, 1024 * 1024, |out| {
                encode_shared_body(out, state.as_ref(), Some(10))
            })
            .await?;
        assert_eq!(encoded.as_str(), delta_shared);
        drop(encoded);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
}
