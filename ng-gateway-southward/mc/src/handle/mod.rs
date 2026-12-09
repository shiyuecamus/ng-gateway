//! Gateway collection and governed control over bounded native MC sessions.

use crate::{
    connection::{Connection, PreparedRead},
    control,
    types::{McChannel, McDevice, McParameter, McPoint},
    value_codec::McCodec,
};
use arc_swap::ArcSwapOption;
use chrono::Utc;
use futures::future;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    generation::CapabilityVersion,
    sample::PointSample,
    value::NGValue,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{
        codec::ValueCodec, concurrency::CollectorConcurrencyProfile, supervised::SouthwardHandle,
        types::AccessMode, validation::downcast_parameters, CollectItem, CollectionGroupKey,
        RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
};
use ng_proto_mc::planner::{ReadFrame, ReadPlan, ReadReply, ReadSpec, ReadStatus};
use std::{
    mem,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// Precompiled immutable MC collection plan holding validated points, native `ReadPlan`,
/// and pre-encoded wire frames ready for O(1) atomic clone dispatch.
#[derive(Debug)]
struct CompiledMcPlan {
    cache_key: CollectionPlanCacheKey,
    devices: Box<[(i32, Arc<str>)]>,
    points: Box<[Arc<McPoint>]>,
    read_plan: Option<ReadPlan>,
    requests: Box<[PreparedRead]>,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledMcPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

/// Independent serial associations provide bounded channel-level parallelism.
pub struct McSessionPool {
    sessions: Vec<Arc<Connection>>,
    next: AtomicUsize,
}

impl McSessionPool {
    /// Publish only a complete nonempty set of initialized association owners.
    pub fn new(sessions: Vec<Arc<Connection>>) -> DriverResult<Self> {
        if sessions.is_empty() {
            return Err(DriverError::ConfigurationError(
                "MC connection pool is empty".into(),
            ));
        }
        Ok(Self {
            sessions,
            next: AtomicUsize::new(0),
        })
    }

    /// Retain one owned session across an asynchronous control dispatch.
    fn pick(&self) -> Arc<Connection> {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.sessions.len();
        Arc::clone(&self.sessions[index])
    }
}

/// Attempt-published handle; only the actual session owner mutates transport state.
pub struct McHandle {
    inner: Arc<McChannel>,
    pool: ArcSwapOption<McSessionPool>,
}

impl McHandle {
    /// Construct a data-plane handle without transport I/O.
    pub fn new(inner: Arc<McChannel>) -> Self {
        Self {
            inner,
            pool: ArcSwapOption::from(None),
        }
    }

    /// Publish a fully initialized attempt's pool.
    pub(crate) fn attach_pool(&self, pool: Arc<McSessionPool>) {
        self.pool.store(Some(pool));
    }

    /// Withdraw dispatch access before cancelling and joining its actual owners.
    pub(crate) fn detach_pool(&self) {
        self.pool.store(None);
    }

    /// An owned immutable pool snapshot must cross the following await.
    fn load_pool(&self) -> DriverResult<Arc<McSessionPool>> {
        self.pool.load_full().ok_or(DriverError::ServiceUnavailable)
    }

    /// Check host route ownership and exact physical coverage before any wire preparation.
    fn check_control(
        &self,
        device: &dyn RuntimeDevice,
        request: ControlBindingRequest<'_>,
        context: &ControlContext,
    ) -> DriverResult<()> {
        let target = context.target();
        if target.channel_id != self.inner.id
            || target.device_id != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "MC control context does not own this device route".into(),
            ));
        }
        let actual = self.resolve_control_binding(target.binding.authority_id, request)?;
        if !target.binding.covers(&actual) {
            return Err(DriverError::InvalidStateError(
                "MC authorization does not cover the current physical write plan".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl SouthwardHandle for McHandle {
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        control::resolve(&self.inner.config, authority_id, request)
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        device
            .downcast_ref::<McDevice>()
            .map(|device| CollectionGroupKey::from_u64(0x4d43_4348, device.channel_id as u64))
    }

    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::concurrent(self.inner.config.connection_count)
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        let pool = self.pool.load_full()?;
        let limits = self.inner.config.limits().ok()?;
        Some(SessionCapabilities {
            version: CapabilityVersion::initial(),
            pdu_bytes: limits.frame_bytes.min(u32::MAX as usize) as u32,
            namespace_version: 0,
            max_items_per_request: limits.items.min(u32::MAX as usize) as u32,
            max_in_flight_requests: pool.sessions.len().min(u16::MAX as usize) as u16,
        })
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        let limits = self.inner.config.limits()?;
        let mut devices = Vec::with_capacity(items.len());
        let mut points = Vec::new();
        let mut specs = Vec::new();
        let mut retained = mem::size_of::<CompiledMcPlan>();

        for (device, device_points) in items {
            let device = device.downcast_ref::<McDevice>().ok_or_else(|| {
                DriverError::ConfigurationError("collection device is not MC".into())
            })?;
            if device.channel_id != self.inner.id {
                return Err(DriverError::ValidationError(
                    "MC collection device belongs to another channel".into(),
                ));
            }
            let dev_name: Arc<str> = Arc::from(device.device_name.as_str());
            retained = retained
                .saturating_add(mem::size_of::<(i32, Arc<str>)>())
                .saturating_add(dev_name.len());
            devices.push((device.id, dev_name));

            for point in device_points.iter() {
                let point = Arc::clone(point).downcast_arc::<McPoint>().map_err(|_| {
                    DriverError::ConfigurationError("collection point is not MC".into())
                })?;
                if point.device_id != device.id {
                    return Err(DriverError::ValidationError(
                        "MC collection point belongs to another device".into(),
                    ));
                }
                if !matches!(point.access_mode, AccessMode::Read | AccessMode::ReadWrite) {
                    continue;
                }
                if points.len() >= limits.items {
                    return Err(DriverError::ValidationError(
                        "MC collection exceeds the operation item budget".into(),
                    ));
                }
                let address = point.address.logical.ok_or_else(|| {
                    DriverError::ConfigurationError("MC point address is unresolved".into())
                })?;
                specs.push(ReadSpec {
                    address,
                    value_bytes: McCodec::value_bytes(
                        address,
                        point.wire_data_type(),
                        point.string_len_bytes,
                    )?,
                });
                retained = retained.saturating_add(mem::size_of::<Arc<McPoint>>());
                points.push(point);
            }
        }

        let (read_plan, requests) = if points.is_empty() {
            (None, Vec::new())
        } else {
            // Native frame ownership remains global: aliases and coupled fields read once.
            let plan = ReadPlan::new(limits, &specs)
                .map_err(|error| DriverError::ValidationError(error.to_string()))?;
            let pool = self.load_pool()?;
            let requests = pool.sessions[0].prepare_reads(plan.frames())?;
            retained = retained
                .saturating_add(
                    plan.frames()
                        .len()
                        .saturating_mul(mem::size_of::<ReadFrame>()),
                )
                .saturating_add(points.len().saturating_mul(mem::size_of::<usize>()));
            for req in &requests {
                retained = retained
                    .saturating_add(mem::size_of::<PreparedRead>())
                    .saturating_add(req.wire_len());
            }
            (Some(plan), requests)
        };

        let lease = budget.reserve(retained).ok_or(DriverError::DataAdmission)?;
        Ok(Arc::new(CompiledMcPlan {
            cache_key: plan_key,
            devices: devices.into_boxed_slice(),
            points: points.into_boxed_slice(),
            read_plan,
            requests: requests.into_boxed_slice(),
            lease,
        }))
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan.downcast_ref::<CompiledMcPlan>().ok_or_else(|| {
            DriverError::ConfigurationError("Unexpected compiled MC collection plan".into())
        })?;
        let mut output = CollectionOutput::new(
            &context,
            compiled
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            0,
        )?;
        let collection = async {
            let Some(read_plan) = compiled.read_plan.as_ref() else {
                return Ok(output);
            };
            let pool = self.load_pool()?;
            let count = pool.sessions.len().min(compiled.requests.len());
            let mut groups = (0..count).map(|_| Vec::new()).collect::<Vec<_>>();
            for (index, request) in compiled.requests.iter().enumerate() {
                groups[index % count].push((index, request.clone()));
            }
            let workers = groups.into_iter().enumerate().map(|(index, jobs)| {
                let session = Arc::clone(&pool.sessions[index]);
                let cancel = context.cancellation().clone();
                let deadline = context.deadline();
                async move {
                    let mut completed = Vec::with_capacity(jobs.len());
                    for (index, request) in jobs {
                        let (reply, received_at) = session
                            .read_request(request, deadline, cancel.clone())
                            .await;
                        let unavailable = matches!(reply, ReadReply::Unavailable);
                        completed.push((index, reply, received_at));
                        if unavailable {
                            break;
                        }
                    }
                    completed
                }
            });
            let mut replies = vec![ReadReply::Unavailable; read_plan.frames().len()];
            let mut reception_times = vec![None; read_plan.frames().len()];
            for completed in future::join_all(workers).await {
                for (index, reply, received_at) in completed {
                    replies[index] = reply;
                    reception_times[index] = received_at;
                }
            }
            for ((result, frame), point) in read_plan
                .project(&replies)
                .into_iter()
                .zip(read_plan.frame_indices())
                .zip(compiled.points.iter())
            {
                let received_at = reception_times[frame];
                if result.status != ReadStatus::Success {
                    tracing::debug!(point_id = point.id, status = ?result.status, "MC point was not observed");
                    continue;
                }
                let (Some(payload), Some(received_at)) = (result.value, received_at) else {
                    continue;
                };
                let address = point.address.logical.ok_or_else(|| {
                    DriverError::ConfigurationError("MC point address is unresolved".into())
                })?;
                let heap_bytes =
                    McCodec::projection_heap_bytes(point.wire_data_type(), payload.len())?;
                output.project(point.id, heap_bytes, |expected| {
                    let wire_value = match McCodec::decode(
                        address,
                        point.wire_data_type(),
                        point.string_len_bytes,
                        &payload,
                    ) {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::warn!(point_id = point.id, %error, "MC native scalar was rejected");
                            return Ok(None);
                        }
                    };
                    let value = match ValueCodec::wire_to_logical_value(
                        &wire_value,
                        point.wire_data_type(),
                        point.logical_data_type(),
                        &point.transform,
                    ) {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::warn!(point_id = point.id, %error, "MC wire-to-logical conversion failed");
                            return Ok(None);
                        }
                    };
                    Ok(Some(PointSample::observed(
                        point.id,
                        Arc::clone(&expected.point_key),
                        value,
                        received_at,
                    )))
                })?;
            }
            Ok(output)
        };
        context.run(collection).await?.finish(Utc::now())
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        self.check_control(
            device.as_ref(),
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: action.as_ref(),
                parameters: &parameters,
            },
            &context,
        )?;
        let parameters = downcast_parameters::<McParameter>(parameters)?;
        let specs = parameters
            .iter()
            .map(|(parameter, value)| {
                control::prepare(
                    &self.inner.config,
                    parameter.address.logical.as_ref(),
                    parameter.wire_data_type(),
                    parameter.string_len_bytes,
                    value,
                )
            })
            .collect::<DriverResult<Vec<_>>>()?;
        let session = self.load_pool()?.pick();
        let prepared = session.prepare_writes(&specs)?;
        context.before_send(ControlSendPhase::Action).await?;
        control::outcome(
            session
                .send_prepared_writes(prepared, context.deadline(), context.cancellation().clone())
                .await,
        )
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        self.check_control(
            device.as_ref(),
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value,
            },
            &context,
        )?;
        let point = point
            .downcast_ref::<McPoint>()
            .ok_or_else(|| DriverError::ConfigurationError("control point is not MC".into()))?;
        let spec = control::prepare(
            &self.inner.config,
            point.address.logical.as_ref(),
            point.wire_data_type(),
            point.string_len_bytes,
            value,
        )?;
        let session = self.load_pool()?.pick();
        let prepared = session.prepare_writes(&[spec])?;
        context
            .before_send(ControlSendPhase::ParameterWrite)
            .await?;
        control::outcome(
            session
                .send_prepared_writes(prepared, context.deadline(), context.cancellation().clone())
                .await,
        )
    }
}

#[cfg(test)]
#[path = "../../tests/unit/handle.rs"]
mod tests;
