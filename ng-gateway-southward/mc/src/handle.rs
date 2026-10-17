//! Gateway collection and governed control over bounded native MC sessions.

use crate::{
    connection::Connection,
    types::{McChannel, McDevice, McParameter, McPoint},
    value_codec::McCodec,
};
use arc_swap::ArcSwapOption;
use chrono::Utc;
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionOutcome},
    control::{ControlBindingRequest, ControlContext, ControlOutcome, ControlSendPhase},
    control_binding::{ControlBinding, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
    northward::buffer::DeviceBuffers,
    sample::PointSample,
    southward::{
        codec::ValueCodec, concurrency::CollectorConcurrencyProfile, supervised::SouthwardHandle,
        types::AccessMode, validation::downcast_parameters, CollectItem, CollectionGroupKey,
        RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    value::NGValue,
};
use ng_proto_mc::planner::{ReadPlan, ReadReply, ReadSpec, ReadStatus};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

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
        crate::control::resolve(&self.inner.config, authority_id, request)
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        device
            .downcast_ref::<McDevice>()
            .map(|device| CollectionGroupKey::from_u64(0x4d43_4348, device.channel_id as u64))
    }

    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::concurrent(self.inner.config.connection_count)
    }

    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let collection = async {
            let limits = self.inner.config.limits()?;
            let mut buffers = HashMap::with_capacity(items.len());
            let mut points = Vec::new();
            let mut specs = Vec::new();
            for (device, device_points) in items {
                let device = device.downcast_ref::<McDevice>().ok_or_else(|| {
                    DriverError::ConfigurationError("collection device is not MC".into())
                })?;
                if device.channel_id != self.inner.id {
                    return Err(DriverError::ValidationError(
                        "MC collection device belongs to another channel".into(),
                    ));
                }
                buffers
                    .entry(device.id)
                    .or_insert_with(|| DeviceBuffers::new(device.device_name.clone()));
                for point in device_points.iter() {
                    let point = point.downcast_ref::<McPoint>().ok_or_else(|| {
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
                    points.push(point);
                }
            }
            if points.is_empty() {
                return Ok(Vec::new());
            }
            // Native frame ownership remains global: aliases and coupled fields read once.
            let plan = ReadPlan::new(limits, &specs)
                .map_err(|error| DriverError::ValidationError(error.to_string()))?;
            let pool = self.load_pool()?;
            let requests = pool.sessions[0].prepare_reads(plan.frames())?;
            let count = pool.sessions.len().min(requests.len());
            let mut groups = (0..count).map(|_| Vec::new()).collect::<Vec<_>>();
            for (index, request) in requests.into_iter().enumerate() {
                groups[index % count].push((index, request));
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
            let mut replies = vec![ReadReply::Unavailable; plan.frames().len()];
            let mut reception_times = vec![None; plan.frames().len()];
            for completed in futures::future::join_all(workers).await {
                for (index, reply, received_at) in completed {
                    replies[index] = reply;
                    reception_times[index] = received_at;
                }
            }
            for ((result, frame), point) in plan
                .project(&replies)
                .into_iter()
                .zip(plan.frame_indices())
                .zip(&points)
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
                let wire_value = match McCodec::decode(
                    address,
                    point.wire_data_type(),
                    point.string_len_bytes,
                    &payload,
                ) {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::warn!(point_id = point.id, %error, "MC native scalar was rejected");
                        continue;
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
                        continue;
                    }
                };
                if let Some(buffer) = buffers.get_mut(&point.device_id) {
                    buffer.push(
                        point.r#type,
                        PointSample::observed(
                            point.id,
                            Arc::from(point.key.as_str()),
                            value,
                            received_at,
                        ),
                    );
                }
            }
            let mut device_ids: Vec<_> = buffers.keys().copied().collect();
            device_ids.sort_unstable();
            let mut data = Vec::with_capacity(device_ids.len() * 2);
            let published_at = Utc::now();
            for device_id in device_ids {
                if let Some(buffer) = buffers.remove(&device_id) {
                    data.extend(buffer.into_northward(device_id, published_at));
                }
            }
            Ok(data)
        };
        let data = context.run(collection).await?;
        CollectionOutcome::from_data(&context, data)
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
                crate::control::prepare(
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
        crate::control::outcome(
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
        let spec = crate::control::prepare(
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
        crate::control::outcome(
            session
                .send_prepared_writes(prepared, context.deadline(), context.cancellation().clone())
                .await,
        )
    }
}

#[cfg(test)]
#[path = "../tests/unit/handle.rs"]
mod tests;
