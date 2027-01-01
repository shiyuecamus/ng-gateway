//! OPC UA southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It provides:
//! - polling reads (`compile_collection_plan` / `execute_compiled_plan`)
//! - writes (`write_point`, `execute_action`)
//! - immutable subscription topology for one activated configuration
//!
//! Connection lifecycle is governed by the SDK supervisor; the current `opcua_client::Session`
//! is attached/detached by `OpcUaSession`.

use crate::types::OpcUaParameter as TypesOpcUaParameter;
mod collect;
pub(crate) mod method;

use super::{
    capacity::SubscriptionCapacity,
    commissioning::observation::Signal,
    node_ref::OpcUaNodeRef,
    subscribe::{CallbackSource, SubscriptionPlan},
    types::{
        DeviceMeta, OpcUaAction, OpcUaChannel, OpcUaDevice, OpcUaParameter, OpcUaPoint, PointMeta,
        PointSnapshot,
    },
    value_codec::OpcUaCodec,
};
use async_trait::async_trait;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        method::{ActionTarget, MethodInput},
        phase::ControlSendPhase,
    },
    generation::CapabilityVersion,
    value::NGValue,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkByteBudget,
    collection::{
        compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::SampleIngress,
    southward::{
        commissioning::{observation::Tap, ObservationScope, Session as ObservationSession},
        model::SouthwardInitContext,
        supervised::SouthwardHandle,
        types::{AccessMode, CollectionType, Status},
        CollectItem, CollectionGroupKey, RuntimeAction, RuntimeDevice, RuntimeParameter,
        RuntimePoint,
    },
    supervision::protocol::ReconnectHandle,
};
use opcua_client::{services::write::Write, Session};
use opcua_core::sync::RwLock;
use opcua_types::{
    admission::shared::SharedDecoded, constants::MAX_ARRAY_LENGTH, NodeId, StatusCode,
    WriteResponse, WriteValue,
};
use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::Instant,
};

/// A fully validated write and its persisted physical identity.
struct ResolvedWrite {
    reference: OpcUaNodeRef,
    request: WriteValue,
}

/// Identity retained while the native owner holds the write payload.
struct WriteTarget {
    reference: OpcUaNodeRef,
    node_id: NodeId,
}

/// A request position points to the immutable normalized physical binding.
/// The namespace index belongs to this particular session, not to node identity.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritePosition {
    binding_index: usize,
    namespace_index: u16,
}

impl WritePosition {
    fn resolve(target: &WriteTarget, binding: &ControlBinding) -> DriverResult<Self> {
        let footprint = target.reference.footprint()?;
        let binding_index = binding.footprints.binary_search(&footprint).map_err(|_| {
            DriverError::InvalidStateError("OPC UA node has no recorded physical binding".into())
        })?;
        Ok(Self {
            binding_index,
            namespace_index: target.node_id.namespace,
        })
    }

    fn result(self, index: usize, code: u32) -> JsonValue {
        json!({"index": index, "bindingIndex": self.binding_index, "namespaceIndex": self.namespace_index, "statusCode": code})
    }
}

/// The largest correlated result, failure diagnostic and field widths are
/// checked by the host inside the actual completion event before any send.
fn write_completion_bound(positions: &[WritePosition]) -> JsonValue {
    let results = positions
        .iter()
        .enumerate()
        .map(|(index, position)| position.result(index, u32::MAX))
        .collect::<Vec<_>>();
    json!({"driverCompletion":{
        "kind":"partialServiceAcceptance",
        "reason":"x".repeat(192),
        "evidence":{"requestHandle":u32::MAX,"responseHandle":u32::MAX,
            "serviceStatus":u32::MAX,"expectedResults":positions.len(),
            "returnedResults":u64::MAX,"results":results,
            "nativeSubmission":"preparedNotEnqueued","nativeErrorCode":u32::MAX}
    }})
}

/// OPC UA data-plane handle.
pub struct OpcUaHandle {
    /// Typed runtime channel configuration.
    inner: Arc<OpcUaChannel>,
    /// Current admitted native Session; owned clones leave the short read lock before awaiting.
    session: RwLock<Option<SharedDecoded<Session>>>,
    /// Supervisor reconnect handle (best-effort).
    reconnect: OnceLock<ReconnectHandle>,

    /// Effective max nodes per `Session::read()` call (0 means unknown).
    read_chunk_size: AtomicU64,
    /// Monotonic capability revision incremented on session attach or adaptive chunk reduction.
    capability_version: AtomicU64,
    /// Monotonic namespace-map epoch incremented each time an initialized session attaches.
    namespace_version: AtomicU64,
    /// Consecutive read timeout counter. Reconnect is requested only after
    /// exceeding [`Self::RECONNECT_TIMEOUT_THRESHOLD`] to avoid churn when
    /// the server is briefly slow.
    consecutive_timeouts: AtomicU64,
    /// Engineering references never contain session-local namespace indexes.
    point_catalog: Vec<PointMeta>,
    device_catalog: HashMap<i32, DeviceMeta>,

    /// Subscription mode config.
    observation: Arc<Tap<Signal>>,
    subscribe_enabled: bool,
    subscribe_batch_size: usize,
    ingress: Arc<dyn SampleIngress>,
    /// Shared host projection credit, retained by the actual callback owner.
    staging: ByteBudget,
}

impl OpcUaHandle {
    /// Collection group key namespace for grouping by channel.
    ///
    /// ASCII: "OPCH"
    const KIND_OPCUA_CHANNEL: u32 = 0x4F50_4348;

    /// Create a new handle from init context (no I/O).
    pub fn new(
        inner: Arc<OpcUaChannel>,
        ingress: Arc<dyn SampleIngress>,
        ctx: &SouthwardInitContext,
        staging: ByteBudget,
    ) -> DriverResult<Self> {
        inner.config.validate()?;
        let subscribe_enabled = inner.collection_type == CollectionType::Report;
        let (point_catalog, device_catalog) = Self::build_catalog(ctx)?;
        let subscribe_batch_size = inner.config.subscribe_batch_size.max(1);
        Ok(Self {
            inner,
            session: RwLock::new(None),
            reconnect: OnceLock::new(),
            read_chunk_size: AtomicU64::new(0),
            capability_version: AtomicU64::new(0),
            namespace_version: AtomicU64::new(0),
            consecutive_timeouts: AtomicU64::new(0),
            point_catalog,
            device_catalog,
            observation: Arc::new(Tap::default()),
            subscribe_enabled,
            subscribe_batch_size,
            ingress,
            staging,
        })
    }

    /// Attach a connected session for this attempt.
    pub(crate) fn attach_session(&self, session: SharedDecoded<Session>) {
        let retired = {
            let mut current = self.session.write();
            self.namespace_version.fetch_add(1, Ordering::AcqRel);
            self.capability_version.fetch_add(1, Ordering::AcqRel);
            current.replace(session)
        };
        drop(retired);
    }

    /// A delayed attempt cannot detach a newer session; retire the owner after unlocking.
    pub(crate) fn detach_session(&self, expected: &SharedDecoded<Session>) -> bool {
        let retired = {
            let mut current = self.session.write();
            if current
                .as_ref()
                .is_some_and(|value| SharedDecoded::ptr_eq(value, expected))
            {
                current.take()
            } else {
                None
            }
        };
        let detached = retired.is_some();
        drop(retired);
        detached
    }

    /// Inject reconnect handle (best-effort, idempotent).
    pub(crate) fn set_reconnect(&self, reconnect: ReconnectHandle) {
        let _ = self.reconnect.set(reconnect);
    }

    fn try_request_reconnect(&self, reason: &'static str) {
        if let Some(h) = self.reconnect.get() {
            let _ = h.try_request_reconnect(reason);
        }
    }

    /// Record a read timeout and request reconnect only after exceeding the threshold.
    ///
    /// Returns `true` if a reconnect was triggered.
    fn record_timeout_and_maybe_reconnect(&self) -> bool {
        let count = self.consecutive_timeouts.fetch_add(1, Ordering::Relaxed) + 1;
        let threshold = self.inner.config.max_timeouts.max(1);
        if count >= threshold {
            tracing::warn!(
                consecutive_timeouts = count,
                threshold,
                "OPC UA consecutive read timeouts exceeded threshold; requesting reconnect"
            );
            self.try_request_reconnect("opcua consecutive read timeouts");
            true
        } else {
            tracing::debug!(
                consecutive_timeouts = count,
                threshold,
                "OPC UA read timeout (below reconnect threshold)"
            );
            false
        }
    }

    /// Reset consecutive timeout counter (called on any successful read).
    fn reset_timeout_counter(&self) {
        self.consecutive_timeouts.store(0, Ordering::Relaxed);
    }

    /// Best-effort update read chunk size from server capacity probe.
    pub(crate) fn set_read_chunk_size(&self, n: usize) {
        let next = n.max(1) as u64;
        let prev = self.read_chunk_size.swap(next, Ordering::AcqRel);
        if prev != next {
            self.capability_version.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Lower the adaptive read chunk ceiling after `BadTooManyOperations` and advance
    /// the published capability revision so subsequent ticks recompile smaller chunks.
    pub(super) fn reduce_read_chunk_size(&self, reduced: usize) {
        let target = reduced.max(1) as u64;
        let updated =
            self.read_chunk_size
                .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    let next = if current == 0 {
                        target
                    } else {
                        current.min(target)
                    };
                    (next != current).then_some(next)
                });
        if updated.is_ok() {
            self.capability_version.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Complete registration for this exact namespace snapshot before the SDK
    /// publishes Connected. The native event loop is the sole long-lived owner.
    pub(crate) async fn initialize_subscriptions(
        &self,
        session: &Session,
        snapshot: Arc<PointSnapshot>,
        capacity: &SubscriptionCapacity,
        deadline: Instant,
        reconnect: ReconnectHandle,
    ) -> DriverResult<()> {
        if !self.subscribe_enabled {
            return Ok(());
        }
        let generation = self
            .ingress
            .generation()
            .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        SubscriptionPlan::new(&snapshot, capacity, self.subscribe_batch_size)?
            .install(
                session,
                Arc::new(CallbackSource {
                    ingress: Arc::clone(&self.ingress),
                    generation,
                    snapshot: Arc::clone(&snapshot),
                    reconnect,
                    staging: self.staging.clone(),
                    observation: Arc::clone(&self.observation),
                }),
                deadline,
                &self.inner.config,
            )
            .await
    }

    /// Validate every configured model before building an immutable engineering catalog.
    fn build_catalog(
        ctx: &SouthwardInitContext,
    ) -> DriverResult<(Vec<PointMeta>, HashMap<i32, DeviceMeta>)> {
        let mut devices = HashMap::with_capacity(ctx.devices.len());
        for device in &ctx.devices {
            let device = device.downcast_ref::<OpcUaDevice>().ok_or_else(|| {
                DriverError::ConfigurationError("RuntimeDevice is not OpcUaDevice".into())
            })?;
            devices.insert(
                device.id,
                DeviceMeta {
                    name: device.device_name.clone(),
                    status: device.status(),
                },
            );
        }
        let mut points = Vec::new();
        for (device_id, configured) in &ctx.points_by_device {
            for point in configured {
                let point = Arc::clone(point)
                    .downcast_arc::<OpcUaPoint>()
                    .map_err(|_| {
                        DriverError::ConfigurationError("RuntimePoint is not OpcUaPoint".into())
                    })?;
                if point.device_id != *device_id || !devices.contains_key(device_id) {
                    return Err(DriverError::ConfigurationError(
                        "OPC UA point belongs to an unregistered device".into(),
                    ));
                }
                points.push(PointMeta {
                    device_id: *device_id,
                    point,
                });
            }
        }
        Ok((points, devices))
    }

    /// Resolve one association's wire addresses only after its NamespaceArray was validated.
    pub(crate) fn resolve_session_nodes(
        &self,
        session: &Session,
    ) -> DriverResult<Arc<PointSnapshot>> {
        let context = session.encoding_context().read();
        let namespaces = context.namespaces();
        let mut snapshot = PointSnapshot {
            devices: self.device_catalog.clone(),
            ..PointSnapshot::default()
        };
        for meta in &self.point_catalog {
            if !self
                .device_catalog
                .get(&meta.device_id)
                .is_some_and(|device| device.status == Status::Enabled)
            {
                continue;
            }
            let node = meta.point.node_id.resolve(namespaces)?;
            if meta.point.readable() {
                snapshot
                    .node_to_meta
                    .entry(node)
                    .or_default()
                    .push(meta.clone());
            }
        }
        Ok(Arc::new(snapshot))
    }

    fn load_session(&self) -> DriverResult<SharedDecoded<Session>> {
        self.session
            .read()
            .as_ref()
            .cloned()
            .ok_or(DriverError::ServiceUnavailable)
    }

    /// Preparation and exclusion resolution consume the same immutable models.
    fn prepare_writes(
        &self,
        session: &Session,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<Vec<ResolvedWrite>> {
        let namespaces = session.encoding_context().read();
        let prepare =
            |reference: &OpcUaNodeRef, value: &NGValue, data_type| -> DriverResult<ResolvedWrite> {
                let node = reference.resolve(namespaces.namespaces())?;
                let variant = OpcUaCodec::value_to_variant(value, data_type).ok_or_else(|| {
                    DriverError::ValidationError(format!(
                        "OPC UA value cannot be encoded as {data_type:?}"
                    ))
                })?;
                Ok(ResolvedWrite {
                    reference: reference.clone(),
                    request: WriteValue::value_attr(node, variant),
                })
            };
        match request {
            ControlBindingRequest::Method { .. } => Err(DriverError::CapabilityNotSupported {
                capability_id: "control.method".into(),
            }),
            ControlBindingRequest::Point {
                device,
                point,
                value,
            } => {
                let device = device.downcast_ref::<OpcUaDevice>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimeDevice is not OpcUaDevice".into())
                })?;
                let point = point.downcast_ref::<OpcUaPoint>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimePoint is not OpcUaPoint".into())
                })?;
                if device.channel_id != self.inner.id
                    || point.device_id != device.id
                    || !matches!(point.access_mode, AccessMode::Write | AccessMode::ReadWrite)
                {
                    return Err(DriverError::ValidationError(
                        "OPC UA writable point does not belong to this channel/device".into(),
                    ));
                }
                Ok(vec![prepare(
                    &point.node_id,
                    value,
                    point.wire_data_type(),
                )?])
            }
            ControlBindingRequest::Action {
                device,
                action,
                parameters,
            } => {
                let device = device.downcast_ref::<OpcUaDevice>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimeDevice is not OpcUaDevice".into())
                })?;
                let action = action.downcast_ref::<OpcUaAction>().ok_or_else(|| {
                    DriverError::ConfigurationError("RuntimeAction is not OpcUaAction".into())
                })?;
                if device.channel_id != self.inner.id
                    || action.device_id != device.id
                    || !matches!(action.target, ActionTarget::Parameters)
                {
                    return Err(DriverError::ValidationError(
                        "OPC UA action does not belong to this channel/device".into(),
                    ));
                }
                if parameters.is_empty() {
                    return Err(DriverError::ValidationError(
                        "OPC UA action has no writes".into(),
                    ));
                }
                let mut unique = HashSet::with_capacity(parameters.len());
                let mut writes = Vec::with_capacity(parameters.len());
                for (parameter, value) in parameters {
                    let parameter =
                        parameter.downcast_ref::<OpcUaParameter>().ok_or_else(|| {
                            DriverError::ConfigurationError(
                                "RuntimeParameter is not OpcUaParameter".into(),
                            )
                        })?;
                    if !action.input_parameters.iter().any(|declared| {
                        let Some(declared) = declared.downcast_ref::<TypesOpcUaParameter>() else {
                            return false;
                        };
                        declared.key == parameter.key
                            && declared.node_id == parameter.node_id
                            && declared.wire_data_type() == parameter.wire_data_type()
                    }) {
                        return Err(DriverError::ValidationError(
                            "OPC UA parameter is not declared by the authorized action".into(),
                        ));
                    }
                    if !unique.insert(&parameter.node_id) {
                        return Err(DriverError::ValidationError("OPC UA action writes the same node more than once; service operation ordering is undefined".into()));
                    }
                    writes.push(prepare(
                        &parameter.node_id,
                        value,
                        parameter.wire_data_type(),
                    )?);
                }
                Ok(writes)
            }
        }
    }

    fn binding_for_writes(
        authority_id: PhysicalAuthorityId,
        writes: &[ResolvedWrite],
    ) -> DriverResult<ControlBinding> {
        if writes.is_empty() {
            return Err(DriverError::ValidationError(
                "OPC UA control has no writes".into(),
            ));
        }
        let mut footprints = writes
            .iter()
            .map(|write| write.reference.footprint())
            .collect::<DriverResult<Vec<_>>>()?;
        footprints.sort_unstable();
        footprints.dedup();
        Ok(ControlBinding {
            authority_id,
            footprints,
            requires_termination: false,
            requires_release: false,
        })
    }

    fn validate_write_session(
        &self,
        session: &SharedDecoded<Session>,
        binding: &ControlBinding,
        targets: &[WriteTarget],
        context: &ControlContext,
    ) -> DriverResult<()> {
        if !self
            .session
            .read()
            .as_ref()
            .is_some_and(|current| SharedDecoded::ptr_eq(current, session))
        {
            return Err(DriverError::InvalidStateError(
                "OPC UA session changed while preparing the operation".into(),
            ));
        }
        if !context.target().binding.covers(binding) {
            return Err(DriverError::ValidationError(
                "OPC UA writes are outside the authorized physical binding".into(),
            ));
        }
        let namespaces = session.encoding_context().read();
        for target in targets {
            if target.reference.resolve(namespaces.namespaces())? != target.node_id {
                return Err(DriverError::InvalidStateError(
                    "OPC UA namespace mapping changed before dispatch".into(),
                ));
            }
        }
        Ok(())
    }

    async fn dispatch_writes(
        &self,
        session: SharedDecoded<Session>,
        writes: Vec<ResolvedWrite>,
        context: ControlContext,
        phase: ControlSendPhase,
    ) -> DriverResult<ControlOutcome> {
        context.remaining()?;
        let binding = Self::binding_for_writes(context.target().binding.authority_id, &writes)?;
        let (targets, values): (Vec<_>, Vec<_>) = writes
            .into_iter()
            .map(|write| {
                (
                    WriteTarget {
                        reference: write.reference,
                        node_id: write.request.node_id.clone(),
                    },
                    write.request,
                )
            })
            .unzip();
        self.validate_write_session(&session, &binding, &targets, &context)?;
        let positions = targets
            .iter()
            .map(|target| WritePosition::resolve(target, &context.target().binding))
            .collect::<DriverResult<Vec<_>>>()?;
        context
            .validate_completion_evidence(write_completion_bound(&positions))
            .await?;
        let request = Write::new(&session)
            .nodes_to_write(values)
            .deadline(context.deadline());
        let request_handle = request.header().request_handle;
        let prepared = tokio::select! {
            biased;
            _ = context.cancellation().cancelled() => return Err(DriverError::InvalidStateError("OPC UA control was cancelled before native preparation".into())),
            result = request.prepare(session.channel()) => result.map_err(|error| {
                if error.status() == StatusCode::BadTcpNotEnoughResources {
                    DriverError::ResourceExhausted { resource: "OPC UA native pending service requests".into() }
                } else {
                    DriverError::SessionError(format!("OPC UA Write preparation failed before dispatch: {error}"))
                }
            })?,
        };
        let permission = async {
            self.validate_write_session(&session, &binding, &targets, &context)?;
            context.before_send(phase).await?;
            self.validate_write_session(&session, &binding, &targets, &context)?;
            context.remaining().map(|_| ())
        }
        .await;
        if let Err(error) = permission {
            // The consuming native submission has not run. The exact request
            // remains owned here and cannot be present in a writer queue.
            return Ok(ControlOutcome::NotSent {
                reason: match error {
                    DriverError::InvalidStateError(message)
                        if message.len() <= 96
                            && message.bytes().all(|byte| (32..=126).contains(&byte)) =>
                    {
                        message
                    }
                    _ => "OPC UA write permission unavailable before submission".into(),
                },
                evidence: json!({
                    "requestHandle": request_handle,
                    "nodes": positions,
                    "nativeSubmission": "preparedNotEnqueued",
                }),
            });
        }
        let response = tokio::select! {
            biased;
            _ = context.cancellation().cancelled() => return Err(DriverError::InvalidStateError("OPC UA control was cancelled; remote effects may be unknown".into())),
            response = prepared.send() => response,
        };
        Ok(match response {
            Ok(response) => classify_write_response(&positions, request_handle, &response),
            Err(error) => ControlOutcome::Indeterminate {
                reason: "OPC UA ended without a complete correlated WriteResponse".into(),
                evidence: Some(
                    json!({"requestHandle":request_handle,"nodes":positions,"nativeErrorCode":error.status().bits()}),
                ),
            },
        })
    }
}

#[async_trait]
impl SouthwardHandle for OpcUaHandle {
    fn prepare_observation(
        &self,
        scope: ObservationScope,
    ) -> DriverResult<Arc<dyn ObservationSession>> {
        if scope.channel_id != self.inner.id
            || self.session.read().is_none()
            || self.ingress.generation().is_err()
        {
            return Err(DriverError::ServiceUnavailable);
        }
        if scope.device.as_ref().is_some_and(|text| {
            text.parse::<i32>().ok().is_none_or(|id| {
                id.to_string() != *text
                    || !self
                        .device_catalog
                        .get(&id)
                        .is_some_and(|device| device.status == Status::Enabled)
            })
        }) {
            return Err(DriverError::ValidationError(
                "unknown active OPC UA device".into(),
            ));
        }
        self.observation.prepare(scope)
    }

    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        let session = self.load_session()?;
        match request {
            ControlBindingRequest::Method {
                device,
                action,
                arguments,
            } => self.method_binding(&session, authority_id, device, action, arguments),
            writes => {
                Self::binding_for_writes(authority_id, &self.prepare_writes(&session, writes)?)
            }
        }
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        device
            .downcast_ref::<OpcUaDevice>()
            .map(|d| CollectionGroupKey::from_u64(Self::KIND_OPCUA_CHANNEL, d.channel_id as u64))
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        let guard = self.session.read();
        guard.as_ref()?;
        let chunk = match self.read_chunk_size.load(Ordering::Acquire) {
            0 => MAX_ARRAY_LENGTH.max(1),
            n => (n as usize).max(1),
        };
        let version =
            CapabilityVersion::from_raw(self.capability_version.load(Ordering::Acquire).max(1))
                .unwrap_or_else(CapabilityVersion::initial);
        let namespace_version = self.namespace_version.load(Ordering::Acquire);
        Some(SessionCapabilities {
            version,
            pdu_bytes: 0,
            namespace_version,
            max_items_per_request: chunk.min(u32::MAX as usize) as u32,
            max_in_flight_requests: self
                .inner
                .config
                .max_concurrent_reads
                .min(u16::MAX as usize) as u16,
        })
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &SdkByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        self.compile_plan(items, plan_key, budget)
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        self.execute_plan(plan, context).await
    }

    async fn invoke_method(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        arguments: Vec<MethodInput>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let session = self.load_session()?;
        self.dispatch_method(
            session,
            device.as_ref(),
            action.as_ref(),
            &arguments,
            context,
        )
        .await
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let session = self.load_session()?;
        let writes = self.prepare_writes(
            &session,
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: action.as_ref(),
                parameters: &parameters,
            },
        )?;
        self.dispatch_writes(session, writes, context, ControlSendPhase::Action)
            .await
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let session = self.load_session()?;
        let writes = self.prepare_writes(
            &session,
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value,
            },
        )?;
        self.dispatch_writes(session, writes, context, ControlSendPhase::ParameterWrite)
            .await
    }
}

/// Operation results preserve ordering and cardinality from the exact Write request.
fn classify_write_response(
    positions: &[WritePosition],
    request_handle: u32,
    response: &WriteResponse,
) -> ControlOutcome {
    // A peer returning more statuses than requested cannot expand the audit.
    // Record its actual count and only positions for which a request exists.
    let results = response.results.as_ref().map(|statuses| {
        positions
            .iter()
            .zip(statuses)
            .enumerate()
            .map(|(index, (position, status))| position.result(index, status.bits()))
            .collect::<Vec<_>>()
    });
    let evidence = json!({"requestHandle":request_handle,"responseHandle":response.response_header.request_handle,
        "serviceStatus":response.response_header.service_result.bits(),"expectedResults":positions.len(),
        "returnedResults":response.results.as_ref().map(Vec::len),"results":results});
    let unresolved = |evidence: JsonValue, reason: &str| ControlOutcome::Indeterminate {
        reason: reason.into(),
        evidence: Some(evidence),
    };
    if response.response_header.request_handle != request_handle
        || !response.response_header.service_result.is_good()
    {
        return unresolved(
            evidence,
            "OPC UA WriteResponse header does not establish a matching successful service response",
        );
    }
    let Some(statuses) = response.results.as_ref() else {
        return unresolved(evidence, "OPC UA WriteResponse omitted per-node results");
    };
    if positions.is_empty() || statuses.len() != positions.len() {
        return unresolved(
            evidence,
            "OPC UA WriteResponse result count differs from the request",
        );
    }
    let good = statuses.iter().filter(|status| status.is_good()).count();
    let bad = statuses.iter().filter(|status| status.is_bad()).count();
    if good + bad != statuses.len() {
        return unresolved(
            evidence,
            "OPC UA returned an uncertain or reserved per-node status",
        );
    }
    if good == statuses.len() {
        ControlOutcome::ServiceAccepted {
            response: Some(evidence),
        }
    } else if bad == statuses.len() {
        ControlOutcome::ProtocolRejected { evidence }
    } else {
        ControlOutcome::PartialServiceAcceptance { evidence }
    }
}

#[cfg(test)]
mod write_result_tests {
    use super::*;
    use opcua_types::{ResponseHeader, StatusCode};
    use std::error::Error as StdError;

    fn response(handle: u32, results: Option<Vec<StatusCode>>) -> WriteResponse {
        WriteResponse {
            response_header: ResponseHeader {
                request_handle: handle,
                service_result: StatusCode::Good,
                ..Default::default()
            },
            results,
            diagnostic_infos: None,
        }
    }
    fn identities() -> [WritePosition; 2] {
        [
            WritePosition {
                binding_index: 1,
                namespace_index: 3,
            },
            WritePosition {
                binding_index: 0,
                namespace_index: 2,
            },
        ]
    }

    #[test]
    fn long_identifiers_are_retained_once_and_the_original_order_is_recoverable(
    ) -> Result<(), Box<dyn StdError>> {
        let targets = (0..20)
            .rev()
            .map(|i| {
                let id = format!("{i:02}{}", "x".repeat(355));
                Ok(WriteTarget {
                    reference: format!("nsu=urn:line;s={id}").parse()?,
                    node_id: NodeId::new(2, id),
                })
            })
            .collect::<DriverResult<Vec<_>>>()?;
        let binding = ControlBinding {
            authority_id: "00000000-0000-4000-8000-000000000001".parse()?,
            footprints: targets
                .iter()
                .map(|target| target.reference.footprint())
                .collect::<DriverResult<_>>()?,
            requires_termination: false,
            requires_release: false,
        }
        .normalize(64, 16_384)?;
        let positions = targets
            .iter()
            .map(|target| WritePosition::resolve(target, &binding))
            .collect::<DriverResult<Vec<_>>>()?;
        let proof = write_completion_bound(&positions);
        let bound = serde_json::to_vec(&proof)?.len();
        assert!(bound < 16_384);
        for statuses in [
            vec![StatusCode::Good; 20],
            vec![StatusCode::BadNotWritable; 20],
            vec![StatusCode::Uncertain; 20],
            vec![StatusCode::Good; 21],
            vec![StatusCode::Good; 19],
        ] {
            let outcome = classify_write_response(&positions, 1, &response(1, Some(statuses)));
            assert!(serde_json::to_vec(&json!({"driverCompletion":outcome}))?.len() <= bound);
        }
        for (i, position) in positions.iter().enumerate() {
            assert_eq!(position.binding_index, 19 - i);
            assert_eq!(
                binding.footprints[position.binding_index],
                targets[i].reference.footprint()?
            );
        }
        Ok(())
    }

    #[test]
    fn only_correlated_complete_good_results_are_service_accepted() {
        let ids = identities();
        assert!(matches!(
            classify_write_response(&ids, 7, &response(7, Some(vec![StatusCode::Good; 2]))),
            ControlOutcome::ServiceAccepted { .. }
        ));
        for actual in [
            response(8, Some(vec![StatusCode::Good; 2])),
            response(7, None),
            response(7, Some(vec![StatusCode::Good])),
            response(7, Some(vec![StatusCode::Good; 3])),
            response(7, Some(vec![StatusCode::Good, StatusCode::Uncertain])),
        ] {
            assert!(matches!(
                classify_write_response(&ids, 7, &actual),
                ControlOutcome::Indeterminate {
                    evidence: Some(_),
                    ..
                }
            ));
        }
        let mut bad_header = response(7, Some(vec![StatusCode::Good; 2]));
        bad_header.response_header.service_result = StatusCode::BadInternalError;
        assert!(matches!(
            classify_write_response(&ids, 7, &bad_header),
            ControlOutcome::Indeterminate { .. }
        ));
    }

    #[test]
    fn partial_acceptance_preserves_every_correlated_node_result() {
        let ids = identities();
        let outcome = classify_write_response(
            &ids,
            7,
            &response(7, Some(vec![StatusCode::Good, StatusCode::BadNotWritable])),
        );
        let ControlOutcome::PartialServiceAcceptance { evidence } = outcome else {
            panic!("mixed confirmed results must remain partial");
        };
        assert_eq!(evidence["results"][0]["bindingIndex"], 1);
        assert_eq!(evidence["results"][1]["bindingIndex"], 0);
        assert_eq!(evidence["results"][1]["namespaceIndex"], 2);
        assert_eq!(
            evidence["results"][1]["statusCode"],
            StatusCode::BadNotWritable.bits()
        );
        assert!(matches!(
            classify_write_response(
                &ids,
                7,
                &response(7, Some(vec![StatusCode::BadNotWritable; 2]))
            ),
            ControlOutcome::ProtocolRejected { .. }
        ));
    }
}

#[cfg(test)]
#[path = "../../tests/unit/handle/control/mod.rs"]
mod control_tests;
