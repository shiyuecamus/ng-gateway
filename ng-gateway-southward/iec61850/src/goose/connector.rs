//! Complete prepared-source publication into one retained native capture generation.

use super::{capture::Opener, prepared::Prepared, runtime::Runtime};
use crate::{
    association,
    config::{config_error, PathStep},
    connector,
    goose::{
        group::{Context as GroupContext, Input, Sources},
        receiver::PointBinding,
    },
    model::{Device, GooseChannel, GoosePoint},
    observation::Signal,
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, PhysicalAuthorityId},
    value::NGValue,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{
        commissioning::{observation::Tap, ObservationScope, Session as ObservationSession},
        model::SouthwardInitContext,
        preparation::{self, Resources},
        supervised::SouthwardHandle,
        transport::{
            ethernet::{EthernetCaptureRegistry, EthernetRuntimeLease},
            SouthwardTransportMeter,
        },
        types::Status,
        CollectItem, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::{
        protocol::{Connector, RunOutcome, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use preparation::{Context, Prepared as PreparationPrepared};

use std::{
    collections::{HashMap, HashSet},
    iter, mem,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

/// GOOSE exposes no polling, parameter write or control service.
pub struct Handle {
    channel_id: i32,
    tap: Arc<Tap<Signal>>,
    domains: Vec<Arc<str>>,
}
#[async_trait::async_trait]
impl SouthwardHandle for Handle {
    fn prepare_observation(
        &self,
        scope: ObservationScope,
    ) -> DriverResult<Arc<dyn ObservationSession>> {
        if self.channel_id != scope.channel_id
            || scope
                .device
                .as_deref()
                .is_some_and(|domain| !self.domains.iter().any(|name| name.as_ref() == domain))
        {
            return Err(config_error("invalid GOOSE observation scope"));
        }
        self.tap.prepare(scope)
    }
    fn resolve_control_binding(
        &self,
        _: PhysicalAuthorityId,
        _: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        Err(config_error("GOOSE subscription has no control binding"))
    }
    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        Some(SessionCapabilities::static_default())
    }
    fn compile_collection_plan(
        &self,
        _: &[CollectItem],
        _: &Arc<CollectionPlan>,
        _: CollectionPlanCacheKey,
        _: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        Err(config_error(
            "GOOSE subscription is report acquisition and cannot be polled",
        ))
    }
    async fn execute_compiled_plan(
        &self,
        _: &Arc<dyn CompiledProtocolPlan>,
        _: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        Err(config_error(
            "GOOSE subscription is report acquisition and cannot be polled",
        ))
    }
    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(config_error("GOOSE subscription cannot execute actions"))
    }
    async fn write_point(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimePoint>,
        _: &NGValue,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(config_error("GOOSE subscription points are read-only"))
    }
}

struct Binding {
    device: Arc<dyn RuntimeDevice>,
    point: Arc<GoosePoint>,
}

/// Sources and their physical opener retain their owners through shutdown and dropped waiters.
pub struct GooseConnector {
    channel: Arc<GooseChannel>,
    prepared: PreparationPrepared,
    bindings: Vec<Vec<Binding>>,
    ingress: Arc<dyn SampleIngress>,
    samples: ByteBudget,
    ethernet: Arc<EthernetCaptureRegistry>,
    meter: Arc<dyn SouthwardTransportMeter>,
    opener: Opener,
    /// Failed connection cleanup remains owned before its first cancellable await.
    retiring: Mutex<Option<Runtime>>,
    handle: Arc<Handle>,
    _memory: EthernetRuntimeLease,
}

impl GooseConnector {
    fn prepared(&self) -> DriverResult<&Prepared> {
        self.prepared
            .resources()
            .downcast_ref::<Prepared>()
            .ok_or_else(|| config_error("GOOSE requires actual host-compiled source resources"))
    }

    fn inputs(&self) -> DriverResult<Vec<Input>> {
        let mut inputs = Vec::new();
        inputs.try_reserve_exact(self.bindings.len()).map_err(|_| {
            DriverError::ResourceExhausted {
                resource: "GOOSE source group references".into(),
            }
        })?;
        for (index, bindings) in self.bindings.iter().enumerate() {
            let source = &self.channel.config.sources[index];
            let mut points = Vec::new();
            points.try_reserve_exact(bindings.len()).map_err(|_| {
                DriverError::ResourceExhausted {
                    resource: "GOOSE point projection references".into(),
                }
            })?;
            for binding in bindings {
                points.push(PointBinding {
                    device: Arc::clone(&binding.device),
                    point: Arc::clone(&binding.point) as Arc<dyn RuntimePoint>,
                    value: binding.point.config.value.native(),
                    quality: binding
                        .point
                        .config
                        .quality
                        .as_ref()
                        .map(|field| field.native()),
                    time: binding
                        .point
                        .config
                        .time
                        .as_ref()
                        .map(|field| field.native()),
                });
            }
            inputs.push(Input {
                id: Arc::from(source.id.as_str()),
                model: self.prepared()?.wire(index)?.into_receiver(
                    source.policy(&self.channel.config.limits),
                    points,
                    self.channel.config.limits.receiver(),
                ),
            });
        }
        Ok(inputs)
    }
}

#[async_trait::async_trait]
impl Connector for GooseConnector {
    type InitContext = SouthwardInitContext;
    type Handle = Handle;
    type Session = GooseSession;

    fn preparation_bytes(channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        let channel = channel
            .downcast_ref::<GooseChannel>()
            .ok_or_else(|| config_error("foreign GOOSE preparation channel"))?;
        channel.config.validate(channel.collection_type)?;
        Prepared::envelope(&channel.config)
    }
    async fn prepare_configuration(context: Context) -> DriverResult<Option<Arc<dyn Resources>>> {
        Prepared::load(context).await.map(Some)
    }

    async fn new(context: SouthwardInitContext) -> DriverResult<Self> {
        let channel = Arc::clone(&context.runtime_channel)
            .downcast_arc::<GooseChannel>()
            .map_err(|_| config_error("foreign GOOSE channel model"))?;
        channel.config.validate(channel.collection_type)?;
        if channel.id <= 0 || channel.id != context.channel_id || channel.period.is_some() {
            return Err(config_error(
                "GOOSE channel ownership and report acquisition are invalid",
            ));
        }
        let prepared = context
            .prepared
            .ok_or_else(|| config_error("GOOSE source preparation is absent"))?;
        let resources = prepared
            .resources()
            .downcast_ref::<Prepared>()
            .ok_or_else(|| config_error("foreign GOOSE prepared resources"))?;
        if !resources.accepts(channel.as_ref()) {
            return Err(config_error(
                "GOOSE preparation differs from the complete channel policy",
            ));
        }
        let memory = context
            .ethernet_captures
            .reserve_runtime(channel.config.limits.max_group_model_bytes)?;
        let point_count = context
            .points_by_device
            .values()
            .try_fold(0usize, |count, points| {
                count
                    .checked_add(points.len())
                    .filter(|count| *count <= channel.config.limits.max_points)
                    .ok_or_else(|| config_error("GOOSE point catalog exceeds its policy"))
            })?;
        let descriptors = point_count
            .checked_mul(2 * mem::size_of::<Binding>() + 512)
            .and_then(|bytes| {
                bytes.checked_add(context.devices.len() * (mem::size_of::<Device>() + 256))
            })
            .and_then(|bytes| {
                bytes.checked_add(channel.config.sources.len() * mem::size_of::<Vec<Binding>>())
            })
            .filter(|bytes| *bytes <= channel.config.limits.max_group_model_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "GOOSE connector descriptor staging".into(),
            })?;
        let mut staging = descriptors;
        for point in context.points_by_device.values().flatten() {
            if let Some(point) = point.downcast_ref::<GoosePoint>() {
                for field in iter::once(&point.config.value)
                    .chain(point.config.quality.as_ref())
                    .chain(point.config.time.as_ref())
                {
                    staging = staging
                        .checked_add(field.path.capacity() * mem::size_of::<PathStep>())
                        .ok_or_else(|| config_error("GOOSE point selector capacity overflow"))?;
                    for step in &field.path {
                        if let PathStep::Component(name) = step {
                            staging = staging.checked_add(name.capacity()).ok_or_else(|| {
                                config_error("GOOSE point selector name overflow")
                            })?;
                        }
                    }
                }
            }
        }
        if staging > channel.config.limits.max_group_model_bytes {
            return Err(DriverError::ResourceExhausted {
                resource: "GOOSE connector selector staging".into(),
            });
        }
        let mut devices = HashMap::new();
        let mut domains = HashSet::new();
        if context.devices.len() > channel.config.limits.max_devices {
            return Err(config_error("GOOSE device catalog exceeds its policy"));
        }
        devices
            .try_reserve(context.devices.len())
            .map_err(|_| config_error("GOOSE device index allocation failed"))?;
        domains
            .try_reserve(context.devices.len())
            .map_err(|_| config_error("GOOSE domain index allocation failed"))?;
        for device in &context.devices {
            let typed = device
                .downcast_ref::<Device>()
                .ok_or_else(|| config_error("foreign GOOSE device model"))?;
            if typed.id <= 0
                || typed.channel_id != channel.id
                || typed.status != Status::Enabled
                || !domains.insert(typed.logical_device.as_ref())
                || devices.insert(typed.id, device).is_some()
            {
                return Err(config_error(
                    "GOOSE logical-device ownership is invalid or duplicated",
                ));
            }
        }
        let mut bindings: Vec<Vec<Binding>> = Vec::new();
        bindings
            .try_reserve_exact(channel.config.sources.len())
            .map_err(|_| config_error("GOOSE source projection allocation failed"))?;
        bindings.resize_with(channel.config.sources.len(), Vec::new);
        let mut ids = HashSet::new();
        ids.try_reserve(point_count)
            .map_err(|_| config_error("GOOSE point identity index allocation failed"))?;
        for (device_id, points) in &context.points_by_device {
            let device = devices
                .get(device_id)
                .ok_or_else(|| config_error("GOOSE points belong to an unregistered device"))?;
            let typed = device
                .downcast_ref::<Device>()
                .ok_or_else(|| config_error("lost GOOSE device model"))?;
            let mut keys = HashSet::new();
            keys.try_reserve(points.len())
                .map_err(|_| config_error("GOOSE point key index allocation failed"))?;
            for point in points {
                let point = Arc::clone(point)
                    .downcast_arc::<GoosePoint>()
                    .map_err(|_| config_error("GOOSE channel requires GOOSE read points"))?;
                point.config.validate()?;
                let index = channel
                    .config
                    .sources
                    .iter()
                    .position(|source| source.id == point.config.source_id)
                    .ok_or_else(|| config_error("GOOSE point selects an absent source"))?;
                if point.id <= 0
                    || point.device_id != *device_id
                    || !ids.insert(point.id)
                    || !keys.insert(Arc::clone(&point.key))
                    || typed.logical_device.as_ref()
                        != channel.config.sources[index].reference.domain
                {
                    return Err(config_error(
                        "GOOSE point ownership, key or source domain is invalid",
                    ));
                }
                if ids.len() > channel.config.limits.max_points {
                    return Err(config_error(
                        "GOOSE registered point count exceeds its policy",
                    ));
                }
                bindings[index]
                    .try_reserve(1)
                    .map_err(|_| config_error("GOOSE source point references allocation failed"))?;
                bindings[index].push(Binding {
                    device: Arc::clone(device),
                    point,
                });
            }
        }
        if bindings.iter().any(Vec::is_empty) {
            return Err(config_error(
                "every required GOOSE source needs a complete enabled point projection",
            ));
        }
        let handle = Arc::new(Handle {
            channel_id: channel.id,
            tap: Arc::new(Tap::default()),
            domains: domains.into_iter().map(Arc::from).collect(),
        });
        let result = Self {
            channel,
            prepared,
            bindings,
            ingress: context.ingress,
            samples: context.pending_ingress,
            ethernet: context.ethernet_captures,
            meter: context.transport_meter,
            opener: Opener::default(),
            retiring: Mutex::new(None),
            handle,
            _memory: memory,
        };
        // Construction validates complete projection/routing without consulting inactive ingress.
        Sources::validate_models(
            result.inputs()?,
            result.channel.id,
            &result.ethernet,
            result
                .channel
                .config
                .limits
                .group(&result.channel.config.capture),
        )?;
        Ok(result)
    }

    async fn connect(&self, context: SessionContext) -> DriverResult<GooseSession> {
        let mut retiring = self.retiring.lock().await;
        if retiring.is_some() {
            return Err(DriverError::ShutdownIncomplete {
                reason: "GOOSE connection cleanup remains retained".into(),
            });
        }
        let generation = self.ingress.generation().map_err(association::error)?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(
                self.channel.connection_policy.connect_timeout_ms,
            ))
            .ok_or_else(|| config_error("GOOSE connect deadline overflow"))?;
        let inputs = self.inputs()?;
        let capture = self
            .opener
            .open(
                self.channel.config.capture.clone(),
                &self.ethernet,
                Arc::clone(&self.meter),
                &context.cancel,
                deadline.into(),
            )
            .await?;
        let sources = Sources::new(
            inputs,
            GroupContext {
                channel_id: self.channel.id,
                generation,
                clock_origin: capture.clock_origin(),
                ingress: Arc::clone(&self.ingress),
                pending_samples: self.samples.clone(),
                ethernet: Arc::clone(&self.ethernet),
            },
            self.channel
                .config
                .limits
                .group(&self.channel.config.capture),
        );
        let mut sources = match sources {
            Ok(sources) => sources,
            Err(cause) => {
                capture.close().map_err(|close| DriverError::ShutdownIncomplete {
                    reason:format!("GOOSE source construction failed: {cause}; capture close failed: {close}"),
                })?;
                return Err(cause);
            }
        };
        sources.observe(&self.handle.tap);
        let runtime = Runtime::new(
            sources,
            capture,
            Duration::from_millis(self.channel.config.health_interval_ms),
        )?;
        if context.cancel.is_cancelled() || Instant::now() >= deadline {
            *retiring = Some(runtime);
            if let Some(runtime) = retiring.as_mut() {
                runtime.shutdown(deadline).await?;
            }
            retiring.take();
            return Err(if context.cancel.is_cancelled() {
                DriverError::ServiceUnavailable
            } else {
                DriverError::Timeout(Duration::from_millis(
                    self.channel.connection_policy.connect_timeout_ms,
                ))
            });
        }
        Ok(GooseSession {
            runtime,
            handle: Arc::clone(&self.handle),
            initialization: Duration::from_millis(self.channel.config.initialization_timeout_ms),
            shutdown: Duration::from_millis(self.channel.config.shutdown_timeout_ms),
        })
    }
    fn classify_error(&self, _: FailurePhase, error: &DriverError) -> FailureKind {
        connector::failure_kind(error)
    }
    async fn shutdown(&self) -> DriverResult<()> {
        let mut retiring = self.retiring.lock().await;
        if let Some(runtime) = retiring.as_mut() {
            let deadline = Instant::now()
                .checked_add(Duration::from_millis(
                    self.channel.config.shutdown_timeout_ms,
                ))
                .ok_or_else(|| config_error("GOOSE retained cleanup deadline overflow"))?;
            runtime.shutdown(deadline).await?;
            retiring.take();
        }
        self.opener.shutdown().await
    }
}

/// Initialization and live delivery drive the same retained engine and exact ingress generation.
pub struct GooseSession {
    runtime: Runtime,
    handle: Arc<Handle>,
    initialization: Duration,
    shutdown: Duration,
}
#[async_trait::async_trait]
impl Session for GooseSession {
    type Handle = Handle;
    type Error = DriverError;
    fn handle(&self) -> &Arc<Handle> {
        &self.handle
    }
    async fn init(&mut self, context: &SessionContext) -> DriverResult<()> {
        let deadline = Instant::now()
            .checked_add(self.initialization)
            .ok_or_else(|| config_error("GOOSE initialization deadline overflow"))?;
        self.runtime.initialize(&context.cancel, deadline).await
    }
    async fn run(&mut self, context: SessionContext) -> DriverResult<RunOutcome> {
        self.runtime.run(&context.cancel).await?;
        Ok(RunOutcome::Disconnected)
    }
    async fn shutdown(&mut self) -> DriverResult<()> {
        let deadline = Instant::now()
            .checked_add(self.shutdown)
            .ok_or_else(|| config_error("GOOSE shutdown deadline overflow"))?;
        self.runtime.shutdown(deadline).await
    }
}
