//! Authorized live device subscriptions. A single connection owns every frozen
//! view, unconfirmed fragment and applied cursor until retirement.
use super::{
    common::{self, Connection, Event},
    shared_cache::SubscriberGuard,
    transfer::{Advance, Audience, Transfer, TransferError, MAX_AGE},
};
use crate::{
    response::error::WebError,
    streams::{
        traffic::{TrafficPeak, TrafficRefusal},
        Endpoint,
    },
    ManagementServices,
};
use actix_web::{web, Error as ActixError, HttpRequest, HttpResponse};
use ng_gateway_contracts::management::{
    connection::{DecimalU64, StreamReceipt},
    monitor::{MonitorFailure, MonitorRequest, MonitorResponse, MonitorSelection, MonitorWindow},
};
use ng_gateway_domain::{
    authentication::{EffectivePermissionProjection, Permission},
    enums::common::{EntityType, Operation},
    ports::observation::{
        DeviceObservation, DeviceProjection, ObservationBinding, ObservationCursor,
        ObservationFilter,
    },
};
use ng_gateway_models::generation::PolicyGeneration;
use ng_gateway_runtime::admission::ByteLease;
use sha2::{Digest, Sha256};
use std::{mem::size_of, slice, time::Instant};
use uuid::Uuid;
use web::{Data, Payload};

/// Bound the number of immutable versions a stalled connection can pin.
/// All pages remain owned by their source allocation domain.
const MAX_FROZEN: usize = 4;

struct DeviceSubscription {
    projection: DeviceProjection,
    permission: EffectivePermissionProjection,
    applied: Option<ObservationCursor>,
    /// A new transfer or a staged receipt cannot extend an unresolved selection.
    unapplied_since: Option<Instant>,
    transfer: Option<Transfer>,
    stopped: bool,
    gap: bool,
}

impl DeviceSubscription {
    fn expired(&self, now: Instant) -> bool {
        self.unapplied_since
            .is_some_and(|start| now.saturating_duration_since(start) >= MAX_AGE)
            || self.transfer.as_ref().is_some_and(Transfer::expired)
    }

    fn withdraw(&mut self, now: Instant) {
        self.applied = None;
        self.transfer = None;
        self.unapplied_since.get_or_insert(now);
    }

    /// A stopped selection can only be replaced by an explicit new subscription.
    async fn stop(
        &mut self,
        connection: &mut Connection,
        request_id: &str,
        subscription_id: Uuid,
        code: MonitorFailure,
    ) -> Result<(), WebError> {
        self.applied = None;
        self.transfer = None;
        self.unapplied_since = None;
        self.stopped = true;
        connection
            .send(&MonitorResponse::DeviceError {
                request_id,
                subscription_id,
                device_id: self.projection.device_id,
                activation_generation: DecimalU64(self.projection.activation_generation),
                code,
            })
            .await
    }

    /// Discard this device's old view once. Its existing topology and policy
    /// grant stay active while the store repairs the missing source.
    async fn coverage_gap(
        &mut self,
        connection: &mut Connection,
        request_id: &str,
        subscription_id: Uuid,
    ) -> Result<(), WebError> {
        self.withdraw(Instant::now());
        if !self.gap {
            connection
                .send(&MonitorResponse::DeviceError {
                    request_id,
                    subscription_id,
                    device_id: self.projection.device_id,
                    activation_generation: DecimalU64(self.projection.activation_generation),
                    code: MonitorFailure::CoverageGap,
                })
                .await?;
            self.gap = true;
        }
        Ok(())
    }
}

struct Subscription {
    id: Uuid,
    request_id: String,
    policy: PolicyGeneration,
    selection: [u8; 32],
    devices: Vec<DeviceSubscription>,
    bindings: Vec<ObservationBinding>,
    next: usize,
    probe: usize,
    long_turn: bool,
    pending: Vec<(usize, Advance)>,
    _guard: SubscriberGuard,
    _storage: ByteLease,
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

impl Subscription {
    async fn replace(
        connection: &mut Connection,
        request: MonitorRequest,
    ) -> Result<Option<Self>, WebError> {
        connection.require_endpoint().await?;
        let request_id = match &request {
            MonitorRequest::Subscribe { request_id, .. }
            | MonitorRequest::Unsubscribe { request_id } => request_id,
        };
        if request_id.is_empty() || request_id.len() > 128 {
            return Err(WebError::BadRequest("Invalid subscription identity".into()));
        }
        let id = Uuid::new_v4();
        let MonitorRequest::Subscribe {
            request_id,
            channel_id,
            mut device_ids,
            selection,
        } = request
        else {
            connection
                .send(&MonitorResponse::Subscribed {
                    request_id,
                    subscription_id: id,
                    devices: &[],
                })
                .await?;
            return Ok(None);
        };
        let streams = &connection.state.streams;
        if device_ids.is_empty() || device_ids.len() > streams.limits.max_ws_subscriptions {
            streams.traffic.refuse(TrafficRefusal::Subscriptions);
            return Err(WebError::BadRequest("Invalid device count".into()));
        }
        device_ids.sort_unstable();
        if device_ids[0] <= 0 || device_ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(WebError::BadRequest("Invalid or repeated device".into()));
        }
        let (filter, selected_limit) = match &selection {
            MonitorSelection::All => (ObservationFilter::All, 0),
            MonitorSelection::Page {
                offset,
                limit,
                query,
                scope,
            } if (1..=500).contains(limit) && query.len() <= 128 => (
                ObservationFilter::Page {
                    offset: *offset,
                    limit: *limit,
                    query,
                    scope: scope.map(Into::into),
                },
                usize::from(*limit),
            ),
            MonitorSelection::Points { point_ids }
                if device_ids.len() == 1 && (1..=500).contains(&point_ids.len()) =>
            {
                (ObservationFilter::Points(point_ids), point_ids.len())
            }
            _ => return Err(WebError::BadRequest("Invalid point selection".into())),
        };
        let selection_key = Sha256::digest(
            serde_json::to_vec(&selection).map_err(|_| WebError::ServiceUnavailable)?,
        )
        .into();
        let size = size_of::<DeviceSubscription>()
            + 2 * size_of::<ObservationBinding>()
            + size_of::<MonitorWindow>()
            + size_of::<(usize, Advance)>()
            + size_of::<StreamReceipt>()
            + size_of::<[usize; 2]>()
            + 2 * selected_limit * size_of::<u32>();
        let storage = connection
            .state
            .stream_budget
            .reserve(device_ids.len().saturating_mul(size))
            .ok_or(WebError::TooManyRequests)?;
        let policy = connection.current_policy_generation()?;
        let mut devices = Vec::with_capacity(device_ids.len());
        let mut bindings = Vec::with_capacity(device_ids.len());
        let mut windows = Vec::with_capacity(device_ids.len());
        let observation = &connection.state.runtime_observation;
        let requested = Instant::now();
        for device_id in device_ids {
            let permission =
                connection.effective_projection(&combined_device_permission(device_id))?;
            if permission.policy_generation != policy {
                return Err(stale());
            }
            let projection = observation
                .select_device(device_id, filter)
                .ok_or_else(|| WebError::NotFound("Device or point selection".into()))?;
            if channel_id.is_some_and(|c| c != projection.channel_id) {
                return Err(WebError::Forbidden(
                    "Device does not belong to this channel".into(),
                ));
            }
            bindings.push(ObservationBinding::DeviceTopology {
                id: device_id,
                generation: projection.activation_generation,
            });
            windows.push(MonitorWindow {
                device_id,
                channel_id: projection.channel_id,
                activation_generation: DecimalU64(projection.activation_generation),
                matched: projection.matched,
                selected: projection.selected,
            });
            devices.push(DeviceSubscription {
                projection,
                permission,
                applied: None,
                unapplied_since: Some(requested),
                transfer: None,
                stopped: false,
                gap: false,
            });
        }
        let subscription = Self {
            id,
            request_id,
            policy,
            selection: selection_key,
            devices,
            bindings,
            next: 0,
            probe: 0,
            long_turn: false,
            pending: Vec::with_capacity(MAX_FROZEN),
            _guard: connection.state.monitor_body_cache.register_subscriber(),
            _storage: storage,
        };
        subscription.check_current(connection)?;
        streams
            .traffic
            .observe(TrafficPeak::Subscriptions, subscription.devices.len());
        connection
            .send(&MonitorResponse::Subscribed {
                request_id: &subscription.request_id,
                subscription_id: id,
                devices: &windows,
            })
            .await?;
        Ok(Some(subscription))
    }

    fn check_current(&self, connection: &Connection) -> Result<(), WebError> {
        if connection.current_policy_generation()? != self.policy
            || !connection
                .state
                .runtime_observation
                .admit_current(&self.bindings, &mut || {})
        {
            return Err(stale());
        }
        Ok(())
    }

    async fn acknowledge(&mut self, connection: &mut Connection) -> Result<(), WebError> {
        self.check_current(connection)?;
        if self.pending.is_empty() {
            return Err(stale());
        }
        let mut more = false;
        for (index, advance) in self.pending.drain(..) {
            let device = &mut self.devices[index];
            if device.expired(Instant::now()) {
                device
                    .stop(
                        connection,
                        &self.request_id,
                        self.id,
                        MonitorFailure::TransferExpired,
                    )
                    .await?;
                continue;
            }
            let transfer = device.transfer.as_mut().ok_or_else(stale)?;
            let binding = transfer.binding(&device.projection.slots);
            let mut transition = Some(advance);
            let mut applied = None;
            let accepted =
                connection
                    .state
                    .runtime_observation
                    .admit_current(&[binding], &mut || {
                        if let Some(next) = transition.take() {
                            applied = transfer.acknowledge(next);
                        }
                    });
            if device.expired(Instant::now()) {
                device
                    .stop(
                        connection,
                        &self.request_id,
                        self.id,
                        MonitorFailure::TransferExpired,
                    )
                    .await?;
                continue;
            }
            if !accepted {
                device
                    .coverage_gap(connection, &self.request_id, self.id)
                    .await?;
                continue;
            }
            if let Some(cursor) = applied {
                device.applied = Some(cursor);
                device.transfer = None;
                device.unapplied_since = None;
            } else {
                more = true;
            }
        }
        if more {
            connection.schedule_continuation();
        }
        Ok(())
    }

    async fn tick(&mut self, connection: &mut Connection) -> Result<(), WebError> {
        self.check_current(connection)?;
        if !connection.can_send_batch() {
            return Ok(());
        }
        // Check all devices before picking a batch. A busy sibling or a
        // missing snapshot must not hide an expired device behind a full frame.
        for device in &mut self.devices {
            if !device.stopped && device.expired(Instant::now()) {
                device
                    .stop(
                        connection,
                        &self.request_id,
                        self.id,
                        MonitorFailure::TransferExpired,
                    )
                    .await?;
            }
        }
        let mut batch = connection.batch()?;
        let mut frozen = self
            .devices
            .iter()
            .filter(|device| device.transfer.is_some())
            .count();
        let count = self.devices.len();
        let start = self.next;
        let probe = if count > MAX_FROZEN && frozen == MAX_FROZEN - 1 && !self.long_turn {
            (0..count)
                .map(|step| (self.probe + step) % count)
                .find(|&i| !self.devices[i].stopped && self.devices[i].transfer.is_none())
        } else {
            None
        };
        // A near-full short snapshot cannot take the first slot on consecutive
        // rounds. Long transfers keep a guaranteed turn even under churn.
        self.long_turn = probe.is_some();
        if let Some(index) = probe {
            self.probe = (index + 1) % count;
        }
        let regular = (0..count)
            .map(|step| (start + step) % count)
            .filter(|&i| Some(i) != probe);
        for index in probe.into_iter().chain(regular) {
            let device = &mut self.devices[index];
            if device.stopped {
                continue;
            }
            if let Some(active) = device.transfer.as_ref() {
                let binding = active.binding(&device.projection.slots);
                if !connection
                    .state
                    .runtime_observation
                    .admit_current(&[binding], &mut || {})
                {
                    device
                        .coverage_gap(connection, &self.request_id, self.id)
                        .await?;
                    frozen -= 1;
                    continue;
                }
            }
            let fresh = device.transfer.is_none();
            // Reserve the final slot for one-batch work while long transfers
            // compete. Probe at most one extra immutable view per round.
            let single_part = Some(index) == probe;
            if fresh {
                if frozen == MAX_FROZEN {
                    continue;
                }
                if !single_part && count > MAX_FROZEN && frozen == MAX_FROZEN - 1 {
                    continue;
                }
                let Some(observation) = connection
                    .state
                    .runtime_observation
                    .observe_device(&device.projection, device.applied)
                else {
                    if !connection
                        .state
                        .runtime_observation
                        .admit_current(slice::from_ref(&self.bindings[index]), &mut || {})
                    {
                        return Err(stale());
                    }
                    device
                        .coverage_gap(connection, &self.request_id, self.id)
                        .await?;
                    continue;
                };
                let (base, state) = match observation {
                    DeviceObservation::Unchanged => continue,
                    DeviceObservation::Snapshot(state) => (None, state),
                    DeviceObservation::Delta {
                        base_version,
                        state,
                    } => (Some(base_version), state),
                };
                if state.device_id() != device.projection.device_id
                    || state.channel_id() != device.projection.channel_id
                    || state.activation_generation() != device.projection.activation_generation
                    || device
                        .applied
                        .is_some_and(|old| old.version >= state.version())
                    || base
                        .is_some_and(|version| device.applied.map(|c| c.version) != Some(version))
                {
                    return Err(stale());
                }
                device.unapplied_since.get_or_insert_with(Instant::now);
                device.transfer = Some(Transfer::new(state, base)?);
                frozen += 1;
            }
            let transfer = device.transfer.as_ref().ok_or_else(stale)?;
            let target = Audience {
                request_id: &self.request_id,
                subscription_id: self.id,
                permission: device.permission,
                selection: self.selection,
                single_part,
            };
            let outcome = transfer
                .append(
                    &mut batch,
                    &connection.state.monitor_body_cache,
                    target,
                    connection.state.streams.limits.max_ws_snapshot_entries,
                )
                .await;
            match outcome {
                Ok(Some(advance)) => {
                    self.pending.push((index, advance));
                }
                Ok(None) => {
                    // Nothing on the wire owns this candidate yet.
                    if fresh {
                        device.transfer = None;
                        frozen -= 1;
                    }
                    if !single_part {
                        self.next = index;
                        break;
                    }
                }
                Err(TransferError::Device(code)) => {
                    frozen -= 1;
                    device
                        .stop(connection, &self.request_id, self.id, code)
                        .await?;
                }
                Err(TransferError::Connection(error)) => return Err(error),
            };
            if !single_part {
                self.next = (index + 1) % count;
            }
        }
        if !batch.is_empty() {
            let mut sources = Vec::with_capacity(self.pending.len());
            for (index, _) in &self.pending {
                let device = &self.devices[*index];
                if device.expired(Instant::now()) {
                    // The batch hasn't been sent. Preserve healthy cursors and
                    // retire expired selections before the next encoding.
                    self.pending.clear();
                    connection.schedule_continuation();
                    return Ok(());
                }
                sources.push(
                    device
                        .transfer
                        .as_ref()
                        .ok_or_else(stale)?
                        .binding(&device.projection.slots),
                );
            }
            if connection
                .send_batch(batch, self.policy, sources, Vec::new())
                .await?
            {
                for (index, _) in &self.pending {
                    self.devices[*index].gap = false;
                }
            } else {
                // No bytes were enqueued. Keep every healthy cursor in place.
                self.pending.clear();
                self.check_current(connection)?;
                connection.schedule_continuation();
            }
        }
        Ok(())
    }
}

fn stale() -> WebError {
    WebError::Conflict("Monitor source changed during transfer".into())
}

async fn run(connection: &mut Connection) -> Result<(), WebError> {
    let mut selected: Option<Subscription> = None;
    loop {
        match connection.event().await? {
            Event::Closed => return Ok(()),
            Event::Selection(request) => {
                connection.discard_inflight();
                drop(selected.take());
                selected = Subscription::replace(connection, request).await?;
            }
            Event::PolicyChanged => {
                let policy = connection.current_policy_generation()?;
                connection
                    .state
                    .monitor_body_cache
                    .invalidate_for_policy_generation(policy);
                if let Some(sub) = &selected {
                    for device in &sub.devices {
                        connection.effective_projection(&combined_device_permission(
                            device.projection.device_id,
                        ))?;
                    }
                    if policy != sub.policy {
                        return Err(stale());
                    }
                }
            }
            Event::Ack => {
                selected
                    .as_mut()
                    .ok_or_else(stale)?
                    .acknowledge(connection)
                    .await?
            }
            Event::Tick => {
                if let Some(sub) = &mut selected {
                    sub.tick(connection).await?;
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::{
        super::{common::Batch, shared_cache::SharedWsBodyCache},
        *,
    };
    use crate::streams::traffic::StreamTraffic;
    use chrono::{DateTime, Utc};
    use ng_gateway_contracts::management::{
        connection::ApplicationState,
        monitor::{
            FragmentBoundary, FragmentHeader, MonitorChange, MonitorCounts, MonitorDeviceView,
            MonitorSample, MonitorScope, TransferKind,
        },
    };
    use ng_gateway_domain::ports::observation::{
        ObservationSlots, ObservedDeviceState, ObservedSampleVisitor,
    };
    use ng_gateway_models::{key::SnapshotScope, sample::PointSample, value::NGValue};
    use ng_gateway_runtime::admission::ByteBudget;
    use serde_json::Value;
    use std::{
        error::Error,
        sync::{Arc, RwLock},
        time::Duration,
    };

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

        fn scope_count(&self, scope: SnapshotScope) -> usize {
            if scope == SnapshotScope::Telemetry {
                self.telemetry.len()
            } else {
                0
            }
        }

        fn visit_from(&self, start: u32, visit: &mut ObservedSampleVisitor<'_>) -> usize {
            let mut inspected = 0;
            for (index, (_, sample)) in self.telemetry.iter().enumerate().skip(start as usize) {
                inspected += 1;
                if visit(index as u32, SnapshotScope::Telemetry, sample).is_break() {
                    break;
                }
            }
            inspected
        }
    }

    fn fixed_fixture(n: i32) -> Result<FixtureDeviceState, Box<dyn Error>> {
        let dt = "2026-12-27T00:00:00Z".parse::<DateTime<Utc>>()?;
        Ok(FixtureDeviceState {
            device_id: 1,
            channel_id: 1,
            device_name: Arc::from("D1"),
            activation_generation: 1,
            version: 1,
            last_update: Some(dt),
            telemetry: (1..=n)
                .map(|id| {
                    let key: Arc<str> = Arc::from(format!("p{id}"));
                    let sample =
                        PointSample::observed(id, Arc::clone(&key), NGValue::UInt16(1), dt);
                    (key, sample)
                })
                .collect(),
        })
    }

    const MIB: usize = 1024 * 1024;

    /// A succession of individually fresh transfers must not turn an
    /// unresolved subscription into an unlimited lease on frozen views.
    #[test]
    fn repeated_gaps_expire_the_selection_even_without_an_active_fragment(
    ) -> Result<(), Box<dyn Error>> {
        let start = Instant::now();
        let mut device = DeviceSubscription {
            projection: DeviceProjection {
                device_id: 1,
                channel_id: 1,
                activation_generation: 1,
                matched: 4,
                selected: 4,
                slots: ObservationSlots::All,
            },
            permission: audience("recovery").permission,
            applied: None,
            unapplied_since: Some(start),
            transfer: None,
            stopped: false,
            gap: false,
        };
        for turn in 1..30 {
            let now = start + Duration::from_secs(4 * turn);
            let source = Arc::new(fixed_fixture(4)?);
            let retained = Arc::downgrade(&source);
            device.transfer = Some(Transfer::new(source, None)?);
            assert!(retained.upgrade().is_some());
            device.withdraw(now);
            assert!(
                retained.upgrade().is_none(),
                "withdrawn device retained its original"
            );
            assert!(device.transfer.is_none());
            assert!(device.applied.is_none());
            assert!(!device.expired(now));
        }
        let limit = start + Duration::from_secs(120);
        assert!(!device.expired(limit - Duration::from_nanos(1)));
        assert!(device.expired(limit));
        device.transfer = Some(Transfer::new(Arc::new(fixed_fixture(4)?), None)?);
        assert!(device.expired(limit + Duration::from_secs(4)));
        Ok(())
    }

    fn audience(label: &str) -> Audience<'_> {
        Audience {
            request_id: label,
            subscription_id: Uuid::from_u128(1),
            selection: [4; 32],
            single_part: false,
            permission: EffectivePermissionProjection {
                allowed: true,
                policy_generation: PolicyGeneration::initial(),
                cache_projection_key: [5; 32],
            },
        }
    }

    fn batch(budget: &ByteBudget, seq: u64) -> Result<Batch, WebError> {
        Batch::new(seq, MIB, Arc::new(StreamTraffic::default()), budget)
    }

    fn shared_state(
        points: i32,
        version: u64,
    ) -> Result<Arc<dyn ObservedDeviceState>, Box<dyn Error>> {
        let mut state = fixed_fixture(points)?;
        state.version = version;
        for (index, (key, sample)) in state.telemetry.iter_mut().enumerate() {
            let value = match index {
                0 => NGValue::Int64(9_007_199_254_740_995 + i64::try_from(version)?),
                1 => NGValue::UInt64(u64::MAX),
                _ => NGValue::Float64(10.0 + index as f64 + version as f64 * 0.1),
            };
            *sample = PointSample::observed(
                sample.point_id,
                Arc::clone(key),
                value,
                sample.received_time.ok_or("missing sample time")?,
            );
        }
        Ok(Arc::new(state))
    }

    #[tokio::test]
    async fn subscribers_share_one_body_per_version_and_keep_private_headers(
    ) -> Result<(), Box<dyn Error>> {
        let ticks = 120_u64;
        for subscribers in [0_u64, 1, 32, 128] {
            for (points, delta) in [(2, true), (128, false)] {
                let budget = ByteBudget::try_new(32 * MIB)?;
                let cache = Arc::new(SharedWsBodyCache::new(&budget, 8 * MIB)?);
                let baseline = budget.used_bytes();
                let guards: Vec<_> = (0..subscribers)
                    .map(|_| cache.register_subscriber())
                    .collect();
                let ids: Vec<_> = (0..subscribers)
                    .map(|index| format!("sub-{index:03}"))
                    .collect();
                for tick in 1..=ticks {
                    let version = 10 + tick * 2;
                    let state = shared_state(points, version)?;
                    for id in &ids {
                        let mut transfer =
                            Transfer::new(Arc::clone(&state), delta.then_some(version - 2))?;
                        let mut batch = batch(&budget, tick)?;
                        let mut target = audience(id);
                        let subscription = Uuid::new_v4();
                        target.subscription_id = subscription;
                        let advance = transfer
                            .append(&mut batch, &cache, target, 4096)
                            .await?
                            .ok_or("missing fragment")?;
                        let frame = batch.finish()?;
                        assert!(std::str::from_utf8(&frame.bytes)?.contains(id));
                        if tick == 1 || tick == ticks {
                            let wire: Value = serde_json::from_slice(&frame.bytes)?;
                            let header = &wire["messages"][0]["header"];
                            assert_eq!(header["request_id"], id.as_str());
                            assert_eq!(header["subscription_id"], subscription.to_string());
                        }
                        assert_eq!(
                            transfer
                                .acknowledge(advance)
                                .ok_or("incomplete transfer")?
                                .version,
                            version
                        );
                    }
                }
                let stats = cache.stats();
                assert_eq!(stats.misses, if subscribers == 0 { 0 } else { ticks });
                assert_eq!(stats.hits, ticks * subscribers.saturating_sub(1));
                drop(guards);
                assert_eq!(cache.stats().entries, 0);
                assert_eq!(budget.used_bytes(), baseline);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn policy_rotation_keeps_permission_projections_isolated() -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(32 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 8 * MIB)?);
        let baseline = budget.used_bytes();
        let guards: Vec<_> = (0..128).map(|_| cache.register_subscriber()).collect();
        let state = shared_state(32, 100)?;
        for generation in 1..=40_i64 {
            for subscriber in 0..128 {
                let mut transfer = Transfer::new(Arc::clone(&state), Some(98))?;
                let mut batch = batch(&budget, 1)?;
                let mut target = audience("churn");
                target.subscription_id = Uuid::new_v4();
                target.permission.policy_generation = generation.try_into()?;
                target.permission.cache_projection_key = if subscriber < 64 {
                    [0x11; 32]
                } else {
                    [0x22; 32]
                };
                let advance = transfer
                    .append(&mut batch, &cache, target, 4096)
                    .await?
                    .ok_or("missing fragment")?;
                let _frame = batch.finish()?;
                assert_eq!(
                    transfer
                        .acknowledge(advance)
                        .ok_or("incomplete transfer")?
                        .version,
                    100
                );
            }
            assert_eq!(cache.stats().misses, u64::try_from(generation)? * 2);
            cache.invalidate_for_policy_generation((generation + 1).try_into()?);
            let stats = cache.stats();
            assert_eq!(stats.entries, 0);
            assert_eq!(stats.misses, u64::try_from(generation)? * 2);
            assert_eq!(stats.hits, u64::try_from(generation)? * 126);
        }
        drop(guards);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn total_and_part_limits_do_not_misclassify_individually_encodable_samples(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(32 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 12 * MIB)?);
        for (count, size, expected) in [(4097, 0, 4095), (97, MIB - 2048, 96)] {
            let mut state = fixed_fixture(count)?;
            state.device_id = count;
            let text: Arc<str> = "a".repeat(size).into();
            if size > 0 {
                for (_, sample) in &mut state.telemetry {
                    *sample = PointSample::observed(
                        sample.point_id,
                        Arc::clone(&sample.point_key),
                        NGValue::String(Arc::clone(&text)),
                        state.last_update.ok_or("missing time")?,
                    );
                }
            }
            let mut transfer = Transfer::new(Arc::new(state), None)?;
            for i in 0..=expected {
                let mut batch = batch(&budget, i + 1)?;
                let attempt = transfer
                    .append(&mut batch, &cache, audience("caps"), 1)
                    .await;
                if i == expected {
                    assert!(matches!(
                        attempt,
                        Err(TransferError::Device(MonitorFailure::TransferLimit))
                    ));
                    assert!(batch.is_empty());
                    break;
                }
                let advance = attempt?.ok_or("unexpected deferral")?;
                let frame = batch.finish()?;
                assert!(frame.bytes.len() > size && frame.bytes.len() <= MIB);
                assert_eq!(frame.receipts[0].state, ApplicationState::Staged);
                assert!(transfer.acknowledge(advance).is_none());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn short_transfer_slot_and_item_failure_leave_the_batch_usable(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(16 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 8 * MIB)?);
        let mut batch = batch(&budget, 1)?;
        let mut only_short = audience("mixed");
        only_short.single_part = true;
        let long = Transfer::new(Arc::new(fixed_fixture(4000)?), None)?;
        assert!(long
            .append(&mut batch, &cache, only_short, 4096)
            .await?
            .is_none());
        let mut huge = fixed_fixture(1)?;
        huge.device_id = 2;
        huge.telemetry[0].1 = PointSample::observed(
            1,
            "wide".into(),
            NGValue::String("x".repeat(MIB).into()),
            huge.last_update.ok_or("date")?,
        );
        let huge = Transfer::new(Arc::new(huge), None)?;
        assert!(matches!(
            huge.append(&mut batch, &cache, audience("mixed"), 4096)
                .await,
            Err(TransferError::Device(MonitorFailure::ItemTooLarge))
        ));
        let mut small = fixed_fixture(1)?;
        small.device_id = 5;
        let mut small = Transfer::new(Arc::new(small), None)?;
        let advance = small
            .append(&mut batch, &cache, audience("mixed"), 4096)
            .await?
            .ok_or("starved")?;
        let encoded = batch.finish()?;
        let wire: Value = serde_json::from_slice(&encoded.bytes)?;
        assert_eq!(encoded.receipts.len(), 1);
        assert_eq!(wire["messages"][0]["header"]["meta"]["id"], 5);
        assert_eq!(wire["messages"][0]["boundary"], "last");
        assert_eq!(small.acknowledge(advance).ok_or("cursor")?.version, 1);
        Ok(())
    }

    #[tokio::test]
    async fn stream_batches_obey_both_configured_and_client_limits() -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(32 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 16 * MIB)?);
        let transfer = Transfer::new(Arc::new(fixed_fixture(4000)?), None)?;
        for configured in [65536, MIB, 2 * MIB] {
            let mut batch = Batch::new(1, configured, Arc::new(StreamTraffic::default()), &budget)?;
            transfer
                .append(&mut batch, &cache, audience("limit"), 4096)
                .await?
                .ok_or("first fragment was deferred")?;
            let size = batch.finish()?.bytes.len();
            let expected = configured.min(1_048_576);
            assert!(size <= expected && size > expected - 1024);
        }
        Ok(())
    }

    #[tokio::test]
    async fn full_device_and_sparse_delta_resume_exactly_once_under_the_default_limit(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(32 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 16 * MIB)?);
        let baseline = budget.used_bytes();
        let guard = cache.register_subscriber();
        for (n, delta) in [0, 1000, 1822, 1823, 2000, 2500, 5000, 10_000, 100_000]
            .into_iter()
            .map(|n| (n, false))
            .chain([(5000, true)])
        {
            let mut fixture = fixed_fixture(n)?;
            fixture.device_id = n + 1;
            fixture.version = if delta { 106 } else { 100 };
            let mut transfer = Transfer::new(Arc::new(fixture), delta.then_some(100))?;
            let mut offset = 0;
            let mut frames = 0;
            let mut peak = 0;
            let mut token = None;
            loop {
                let mut batch = batch(&budget, frames + 1)?;
                let advance = transfer
                    .append(
                        &mut batch,
                        &cache,
                        audience("00000000-0000-4000-8000-000000000001"),
                        4096,
                    )
                    .await?
                    .ok_or("did not progress")?;
                let encoded = batch.finish()?;
                assert!(encoded.bytes.len() <= MIB);
                peak = peak.max(encoded.bytes.len());
                let view: Value = serde_json::from_slice(&encoded.bytes)?;
                let message = &view["messages"][0];
                let head = &message["header"];
                assert_eq!(head["offset"], offset);
                assert_eq!(head["part"], frames);
                assert_eq!(head["totals"]["telemetry"], n);
                assert_eq!(head["version"], if delta { "106" } else { "100" });
                if delta {
                    assert_eq!(head["transfer"]["base_version"], "100");
                }
                let receipt = encoded.receipts[0];
                assert_eq!(head["transfer_id"], receipt.transfer_id.to_string());
                assert_eq!(
                    *token.get_or_insert(receipt.transfer_id),
                    receipt.transfer_id
                );
                assert_eq!(u64::from(receipt.part), frames);
                for change in message["changes"].as_array().ok_or("missing changes")? {
                    assert_eq!(change["slot"], offset);
                    offset += 1;
                    assert_eq!(change["sample"]["point_id"], offset);
                    assert_eq!(change["sample"]["point_key"], format!("p{offset}"));
                    assert_eq!(change["sample"]["value"], 1);
                }
                frames += 1;
                assert!(frames <= 128);
                let cursor = transfer.acknowledge(advance);
                if offset == n {
                    assert_eq!(message["boundary"], "last");
                    assert_eq!(receipt.state, ApplicationState::Applied);
                    assert_eq!(
                        cursor.ok_or("no applied cursor")?.version,
                        if delta { 106 } else { 100 }
                    );
                    break;
                }
                assert_eq!(message["boundary"], "more");
                assert_eq!(receipt.state, ApplicationState::Staged);
                assert!(cursor.is_none());
            }
            if n >= 1822 {
                assert!(peak >= MIB - 1024, "missed fill opportunity at {n}: {peak}");
            }
        }
        drop(guard);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn envelope_includes_utf8_escapes_binary_and_private_identity_at_byte_boundaries(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(32 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 16 * MIB)?);
        let baseline = budget.used_bytes();
        let label = "温度\u{0}\"\\";
        let text = |size: usize| -> Result<Transfer, Box<dyn Error>> {
            let mut state = fixed_fixture(1)?;
            state.device_name = Arc::from("设备\"\\\n");
            state.telemetry[0].1 = PointSample::observed(
                1,
                "a中".into(),
                NGValue::String("x".repeat(size).into()),
                state.last_update.ok_or("date")?,
            );
            Ok(Transfer::new(Arc::new(state), None)?)
        };
        let mut empty = batch(&budget, 1)?;
        text(0)?
            .append(&mut empty, &cache, audience(label), 4096)
            .await?
            .ok_or("empty")?;
        let exact = MIB - empty.finish()?.bytes.len();
        for size in [exact - 1, exact, exact + 1] {
            let mut batch = batch(&budget, 1)?;
            let result = text(size)?
                .append(&mut batch, &cache, audience(label), 4096)
                .await;
            if size > exact {
                assert!(matches!(
                    result,
                    Err(TransferError::Device(MonitorFailure::ItemTooLarge))
                ));
            } else {
                result?.ok_or("missing text")?;
                let bytes = batch.finish()?.bytes;
                assert_eq!(bytes.len(), MIB - exact + size);
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes)?["messages"][0]["header"]["request_id"],
                    label
                );
            }
        }
        let mut device = fixed_fixture(1)?;
        device.telemetry[0].1 = PointSample::observed(
            1,
            "b".into(),
            NGValue::Binary(vec![0, 0xab, 0xff].into()),
            device.last_update.ok_or("date")?,
        );
        let mut next = batch(&budget, 2)?;
        Transfer::new(Arc::new(device), None)?
            .append(&mut next, &cache, audience(label), 4096)
            .await?
            .ok_or("missing binary")?;
        let encoded = next.finish()?;
        let wire = serde_json::from_slice::<Value>(&encoded.bytes)?;
        assert_eq!(
            wire["messages"][0]["changes"][0]["sample"]["value"],
            "00abff"
        );
        drop(encoded);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn two_devices_split_and_retry_an_unfitting_record_without_advancing(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(32 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, 16 * MIB)?);
        let baseline = budget.used_bytes();
        let guard = cache.register_subscriber();
        let mut first = Transfer::new(Arc::new(fixed_fixture(1000)?), None)?;
        let mut second = fixed_fixture(1000)?;
        second.device_id = 2;
        let mut second = Transfer::new(Arc::new(second), None)?;
        let mut third = fixed_fixture(1)?;
        third.device_id = 3;
        third.telemetry[0].1 = PointSample::observed(
            1,
            "huge".into(),
            NGValue::String("a".repeat(512 * 1024).into()),
            third.last_update.ok_or("time")?,
        );
        let mut third = Transfer::new(Arc::new(third), None)?;
        let mut mixed = batch(&budget, 1)?;
        let a = first
            .append(&mut mixed, &cache, audience("A"), 4096)
            .await?
            .ok_or("first")?;
        assert!(third
            .append(&mut mixed, &cache, audience("A"), 4096)
            .await?
            .is_none());
        let b = second
            .append(&mut mixed, &cache, audience("A"), 4096)
            .await?
            .ok_or("second")?;
        let encoded = mixed.finish()?;
        assert_eq!(encoded.receipts.len(), 2);
        let value = serde_json::from_slice::<Value>(&encoded.bytes)?;
        let staged = value["messages"][1]["changes"]
            .as_array()
            .ok_or("no changes")?
            .len();
        assert!((1..1000).contains(&staged));
        assert!(first.acknowledge(a).is_some());
        assert!(second.acknowledge(b).is_none());
        drop(encoded);
        let mut another = batch(&budget, 2)?;
        let c = third
            .append(&mut another, &cache, audience("A"), 4096)
            .await?
            .ok_or("retry")?;
        let d = second
            .append(&mut another, &cache, audience("A"), 4096)
            .await?
            .ok_or("resume")?;
        let wire: Value = serde_json::from_slice(&another.finish()?.bytes)?;
        assert_eq!(wire["messages"][0]["header"]["offset"], 0);
        assert_eq!(wire["messages"][1]["header"]["offset"], staged);
        assert!(third.acknowledge(c).is_some());
        assert!(second.acknowledge(d).is_some());
        drop(guard);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn shared_monitor_body_matches_contract_and_encodes_detached_immutable_state(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(4 * MIB)?;
        let cache = Arc::new(SharedWsBodyCache::new(&budget, MIB)?);
        let baseline = budget.used_bytes();
        let now = DateTime::from_timestamp_millis(1_700_000_000_000).ok_or("ts")?;
        let live = RwLock::new(17u16);
        let sample = PointSample::observed(
            5,
            "sample-key".into(),
            NGValue::UInt16(*live.read().map_err(|_| "poison")?),
            now,
        );
        let state: Arc<dyn ObservedDeviceState> = Arc::new(FixtureDeviceState {
            device_id: 7,
            channel_id: 3,
            device_name: "meter".into(),
            activation_generation: 2,
            version: 12,
            last_update: Some(now),
            telemetry: vec![("sample-key".into(), sample.clone())],
        });
        *live.write().map_err(|_| "poison")? = 23;
        for base in [None, Some(10)] {
            let transfer = Transfer::new(Arc::clone(&state), base)?;
            let mut batch = batch(&budget, 1)?;
            let _advance = transfer
                .append(&mut batch, &cache, audience("req-1"), 4096)
                .await?
                .ok_or("incomplete")?;
            let frame = batch.finish()?;
            let contract = MonitorResponse::Fragment {
                header: FragmentHeader {
                    request_id: "req-1",
                    subscription_id: Uuid::from_u128(1),
                    transfer_id: frame.receipts[0].transfer_id,
                    part: 0,
                    offset: 0,
                    activation_generation: DecimalU64(2),
                    version: DecimalU64(12),
                    meta: MonitorDeviceView {
                        id: 7,
                        channel_id: 3,
                        device_name: "meter",
                    },
                    totals: MonitorCounts {
                        telemetry: 1,
                        ..Default::default()
                    },
                    last_update: Some(now),
                    transfer: base.map_or(TransferKind::Snapshot, |base_version| {
                        TransferKind::Delta {
                            base_version: DecimalU64(base_version),
                        }
                    }),
                },
                changes: &[MonitorChange::Upsert {
                    slot: 0,
                    scope: MonitorScope::Telemetry,
                    sample: &MonitorSample::try_from(&sample)?,
                }],
                boundary: FragmentBoundary::Last,
            };
            let expected = format!(
                "{{\"type\":\"batch\",\"sequence\":\"1\",\"messages\":[{}]}}",
                serde_json::to_string(&contract)?
            );
            assert_eq!(frame.bytes, expected.as_bytes());
            drop(frame);
            assert_eq!(cache.stats().entries, 0);
            assert_eq!(budget.used_bytes(), baseline);
        }
        Ok(())
    }
}
