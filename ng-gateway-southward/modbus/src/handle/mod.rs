//! Modbus southward data-plane handle.
//!
//! This is the **only** hot-path object published by the SDK supervision loop.
//! It admits complete original fields and owns one native connection lease for each logical operation.

use super::{
    connection::{Connection, Lease},
    layout::Layout,
    planner::{Function, Input, Limits, Plan},
    types::{ModbusChannel, ModbusConnection, ModbusDevice, ModbusPoint},
    value_codec,
    write::Write,
};
use crate::{
    control::{self, WriteProgress},
    write::Data,
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    sample::PointSample,
    value::NGValue,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    collection::{
        compiled::{CompiledProtocolPlan, PlanLayout},
        output::CollectionOutput,
        plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    southward::{
        codec::ValueCodec, concurrency::CollectorConcurrencyProfile, supervised::SouthwardHandle,
        types::AccessMode, CollectItem, CollectionGroupKey, RuntimeAction, RuntimeDevice,
        RuntimeParameter, RuntimePoint,
    },
};
use std::{
    mem,
    sync::Arc,
    time::{Duration as StdDuration, Instant},
};
use tokio::time;
use tokio_modbus::{
    client::Client,
    slave::{Slave, SlaveContext as _},
    Request, Response,
};

/// Modbus data-plane handle.
pub struct ModbusHandle {
    inner: Arc<ModbusChannel>,
    connection: ArcSwapOption<Connection>,
}

#[cfg(test)]
#[path = "../../tests/unit/handle/control.rs"]
mod control_tests;

#[cfg(test)]
#[path = "../../tests/unit/handle/collection.rs"]
mod collection_tests;

impl ModbusHandle {
    /// ASCII: "MODB"
    const KIND_MODBUS_SLAVE: u32 = 0x4D4F_4442;

    pub fn new(inner: Arc<ModbusChannel>) -> Self {
        Self {
            inner,
            connection: ArcSwapOption::empty(),
        }
    }

    pub(crate) fn attach(&self, connection: Arc<Connection>) {
        self.connection.store(Some(connection));
    }

    pub(crate) fn detach(&self) -> Option<Arc<Connection>> {
        self.connection.swap(None)
    }

    fn connection(&self) -> DriverResult<Arc<Connection>> {
        self.connection
            .load_full()
            .ok_or(DriverError::ServiceUnavailable)
    }

    async fn read(
        &self,
        lease: &mut Lease<'_>,
        owner: &Connection,
        input: Input,
        slave: Slave,
        collection: &CollectionContext,
    ) -> DriverResult<NorthwardReadResult> {
        let local = Instant::now()
            .checked_add(StdDuration::from_millis(
                self.inner.connection_policy.read_timeout_ms,
            ))
            .ok_or_else(|| {
                DriverError::ConfigurationError(
                    "Modbus read timeout overflows monotonic time".into(),
                )
            })?;
        let deadline = collection.deadline().min(local);
        lease.authorize(deadline, collection.cancellation()).await?;
        let request = match input.function {
            Function::Coils => Request::ReadCoils(input.address, input.quantity),
            Function::DiscreteInputs => Request::ReadDiscreteInputs(input.address, input.quantity),
            Function::HoldingRegisters => {
                Request::ReadHoldingRegisters(input.address, input.quantity)
            }
            Function::InputRegisters => Request::ReadInputRegisters(input.address, input.quantity),
        };
        let native = lease.native()?;
        native.set_slave(slave);
        let response = tokio::select! {
            biased;
            _ = owner.cancellation().cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = collection.cancellation().cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(StdDuration::ZERO)),
            response = native.call(request) => response.map_err(|error| DriverError::ExecutionError(error.to_string()))?,
        };
        let response = match response {
            Ok(response) => response,
            Err(exception) => {
                lease.response_completed(2)?;
                return Err(DriverError::ExecutionError(format!(
                    "Modbus native read exception: {exception:?}"
                )));
            }
        };
        let (reply, pdu_length) = match (input.function, response) {
            (Function::Coils, Response::ReadCoils(mut bits))
            | (Function::DiscreteInputs, Response::ReadDiscreteInputs(mut bits)) => {
                let quantity = usize::from(input.quantity);
                let bytes = quantity.div_ceil(8);
                if bits.len() != bytes * 8 || bits[quantity..].iter().any(|bit| *bit) {
                    return Err(DriverError::CodecError(
                        "Modbus bit response has wrong quantity or nonzero unused bits".into(),
                    ));
                }
                bits.truncate(quantity); // Only explicit unused wire padding is removed.
                (NorthwardReadResult::Coils(bits), 2 + bytes)
            }
            (Function::HoldingRegisters, Response::ReadHoldingRegisters(words))
            | (Function::InputRegisters, Response::ReadInputRegisters(words)) => {
                if words.len() != usize::from(input.quantity) {
                    return Err(DriverError::CodecError(
                        "Modbus register response differs from its original quantity".into(),
                    ));
                }
                let length = 2 + words.len() * 2;
                (NorthwardReadResult::Registers(words), length)
            }
            _ => {
                return Err(DriverError::CodecError(
                    "Modbus original read function changed in its response".into(),
                ))
            }
        };
        lease.response_completed(pdu_length)?;
        collection.remaining()?;
        Ok(reply)
    }

    /// A durable grant covers a fully validated batch; every subsequent request
    /// retains the same absolute deadline and the same owned transport lock.
    async fn dispatch_writes(
        &self,
        slave: Slave,
        plans: Vec<Write>,
        context: ControlContext,
        phase: ControlSendPhase,
    ) -> DriverResult<ControlOutcome> {
        if plans.is_empty() {
            return Err(DriverError::ValidationError(
                "Modbus control has no writes".into(),
            ));
        }
        for plan in &plans {
            plan.range()
                .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        }
        let actual = ControlBinding {
            authority_id: context.target().binding.authority_id,
            footprints: control::footprints(slave.0, &plans)?,
            requires_termination: false,
            requires_release: false,
        };
        if !context.target().binding.covers(&actual) {
            return Err(DriverError::InvalidStateError(
                "Modbus encoded write plan exceeds admitted physical scope".into(),
            ));
        }
        let owner = self.connection()?;
        owner.validate_unit(slave.0)?;
        let mut lease = owner
            .acquire(
                context.deadline(),
                context.cancellation(),
                plans
                    .iter()
                    .map(|plan| match &plan.data {
                        Data::Coils(values) => values.capacity(),
                        Data::Registers(values) => values.capacity() * 2,
                        _ => 0,
                    })
                    .sum::<usize>()
                    + plans.capacity() * mem::size_of::<Write>()
                    + 260,
            )
            .await?;
        let mut progress = WriteProgress::new(plans.len());
        context.preflight_batch(progress.completion_bound()).await?;
        let grant = tokio::select! {
            biased;
            _ = owner.cancellation().cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = context.cancellation().cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(context.deadline().into()) => return Err(DriverError::Timeout(StdDuration::ZERO)),
            grant = context.before_send(phase) => grant,
        };
        grant?;
        lease.native()?.set_slave(slave);
        for plan in plans {
            if let Err(error) = lease
                .authorize(context.deadline(), context.cancellation())
                .await
            {
                return progress.outcome(Some(error.to_string()));
            }
            let request = plan.request();
            let result = tokio::select! {
                biased;
                _ = owner.cancellation().cancelled() => None,
                _ = context.cancellation().cancelled() => None,
                _ = time::sleep_until(context.deadline().into()) => None,
                result = lease.native()?.call(request) => Some(result),
            };
            // A dispatch grant or buffered request is not proof of an attempted physical send.
            if lease.written() > 0 {
                progress.attempted += 1;
            }
            let result = match result {
                Some(Ok(response)) => response,
                Some(Err(error)) => return progress.outcome(Some(error.to_string())),
                None => {
                    return progress.outcome(Some(
                        "Modbus original control expired or was cancelled".into(),
                    ))
                }
            };
            match result {
                Err(exception) => {
                    if let Err(error) = lease.response_completed(2) {
                        return progress.outcome(Some(error.to_string()));
                    }
                    progress.exception(slave.0, &plan, exception, lease.written())?;
                    lease.complete();
                    return progress.outcome(None);
                }
                Ok(response) => {
                    let valid = plan.matches(&response);
                    if !valid {
                        return progress.outcome(Some("Modbus response did not echo the exact original address/value/quantity".into()));
                    }
                    if let Err(error) = lease.response_completed(5) {
                        return progress.outcome(Some(error.to_string()));
                    }
                    progress.accepted += 1;
                }
            }
        }
        lease.complete();
        progress.outcome(None)
    }
}

/// Immutable compiled Modbus polling plan cached across steady-state ticks.
#[derive(Debug)]
struct CompiledModbusPlan {
    cache_key: CollectionPlanCacheKey,
    slave_id: u8,
    devices: Box<[(i32, Arc<str>)]>,
    points: Box<[Arc<ModbusPoint>]>,
    inputs: Box<[Input]>,
    plan: Option<Plan>,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledModbusPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

impl ModbusHandle {
    fn compile_group(
        &self,
        items: &[CollectItem],
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<CompiledModbusPlan>> {
        let (first_dev, _) = items.first().ok_or(DriverError::ValidationError(
            "collect_data called with empty items".to_string(),
        ))?;
        let first_md =
            first_dev
                .downcast_ref::<ModbusDevice>()
                .ok_or(DriverError::ConfigurationError(
                    "RuntimeDevice is not ModbusDevice for ModbusHandle".to_string(),
                ))?;
        let slave_id = first_md.slave_id;

        if items.len() > self.inner.config.max_planning_inputs {
            return Err(DriverError::ResourceExhausted {
                resource: "Modbus collection device groups".into(),
            });
        }

        let count = items
            .iter()
            .flat_map(|(_, points)| points.iter())
            .filter(|point| {
                matches!(
                    point.access_mode(),
                    AccessMode::Read | AccessMode::ReadWrite
                )
            })
            .count();
        if count > self.inner.config.max_planning_inputs {
            return Err(DriverError::ResourceExhausted {
                resource: "Modbus logical planning inputs".into(),
            });
        }
        let fixed = PlanLayout::devices::<CompiledModbusPlan>(items)
            .array::<Arc<ModbusPoint>>(count)
            .array::<Input>(count);
        let fixed_bytes = fixed.bytes()?;
        let mut lease = fixed.reserve(budget)?;
        let mut devices = Vec::with_capacity(items.len());
        let mut modbus_points = Vec::with_capacity(count);
        for (dev, points_any) in items.iter() {
            let md = dev
                .downcast_ref::<ModbusDevice>()
                .ok_or(DriverError::ConfigurationError(
                    "RuntimeDevice is not ModbusDevice for ModbusHandle".to_string(),
                ))?;
            if md.slave_id != slave_id {
                return Err(DriverError::ConfigurationError(format!(
                    "collect_data items contain mixed slaveId: expected={slave_id}, got={} (device_id={}, device_name={})",
                    md.slave_id, md.id, md.device_name
                )));
            }
            let name: Arc<str> = Arc::from(dev.device_name());
            devices.push((dev.id(), name));

            for p in points_any.iter() {
                let mp = Arc::clone(p).downcast_arc::<ModbusPoint>().map_err(|_| {
                    DriverError::ConfigurationError("Modbus point has another runtime type".into())
                })?;
                mp.validate()?;
                if mp.device_id != md.id {
                    return Err(DriverError::ConfigurationError(
                        "Modbus point belongs to another device".into(),
                    ));
                }
                if !matches!(mp.access_mode(), AccessMode::Read | AccessMode::ReadWrite) {
                    continue;
                }
                if modbus_points.len() >= self.inner.config.max_planning_inputs {
                    return Err(DriverError::ResourceExhausted {
                        resource: "Modbus logical planning inputs".into(),
                    });
                }
                modbus_points.push(mp);
            }
        }

        let (inputs, plan) = if modbus_points.is_empty() {
            (Vec::new(), None)
        } else {
            let limits = Limits {
                registers: self.inner.config.max_batch_registers,
                bits: self.inner.config.max_batch_bits,
                register_gap: self.inner.config.max_gap_registers,
                bit_gap: self.inner.config.max_gap_bits,
                inputs: self.inner.config.max_planning_inputs,
                references: self.inner.config.max_planning_references,
                value_bytes: self.inner.config.max_collection_bytes,
            };
            let mut inputs = Vec::with_capacity(count);
            for point in &modbus_points {
                inputs.push(Input {
                    function: Function::try_from(point.function_code)?,
                    address: point.address,
                    quantity: point.quantity,
                });
            }
            let mut refused = false;
            let plan = Plan::new(&inputs, limits, |additional| {
                let admitted = fixed_bytes.checked_add(additional).is_some_and(|total| {
                    total <= lease.bytes() || lease.grow(total - lease.bytes())
                });
                refused |= !admitted;
                admitted
            })
            .map_err(|error| {
                if refused {
                    DriverError::DataAdmission
                } else {
                    DriverError::PlannerError(error.to_string())
                }
            })?;
            lease.shrink_to(fixed_bytes + plan.heap_bytes);
            (inputs, Some(plan))
        };

        Ok(Arc::new(CompiledModbusPlan {
            cache_key: plan_key,
            slave_id,
            devices: devices.into_boxed_slice(),
            points: modbus_points.into_boxed_slice(),
            inputs: inputs.into_boxed_slice(),
            plan,
            lease,
        }))
    }

    async fn execute_group(
        &self,
        compiled: &CompiledModbusPlan,
        collection: &CollectionContext,
    ) -> DriverResult<CollectionOutput> {
        let mut output = CollectionOutput::new(
            collection,
            compiled
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            0,
        )?;
        let Some(plan) = compiled.plan.as_ref() else {
            return Ok(output);
        };

        let owner = self.connection()?;
        owner.validate_unit(compiled.slave_id)?;
        let mut lease = owner
            .acquire(
                collection.deadline(),
                collection.cancellation(),
                plan.value_bytes
                    .checked_add(compiled.inputs.len().saturating_mul(
                        mem::size_of::<NorthwardReadResult>()
                            + mem::size_of::<Option<DateTime<Utc>>>(),
                    ))
                    .and_then(|n| n.checked_add(260))
                    .ok_or(DriverError::DataAdmission)?,
            )
            .await?;
        let mut values = compiled
            .inputs
            .iter()
            .map(|input| match input.function {
                Function::Coils | Function::DiscreteInputs => {
                    NorthwardReadResult::Coils(vec![false; usize::from(input.quantity)])
                }
                _ => NorthwardReadResult::Registers(vec![0; usize::from(input.quantity)]),
            })
            .collect::<Vec<_>>();
        let mut received = vec![None; compiled.inputs.len()];
        let slave = Slave(compiled.slave_id);
        for batch in plan.batches() {
            let quantity = batch.quantity;
            let result = self
                .read(
                    &mut lease,
                    &owner,
                    Input {
                        function: batch.function,
                        address: batch.address,
                        quantity,
                    },
                    slave,
                    collection,
                )
                .await?;
            let received_at = Utc::now();
            let length = match &result {
                NorthwardReadResult::Coils(values) => values.len(),
                NorthwardReadResult::Registers(values) => values.len(),
            };
            if length != usize::from(quantity) {
                return Err(DriverError::CodecError(
                    "Modbus response has an incomplete or oversized original quantity".into(),
                ));
            }
            for slice in &batch.slices {
                let count = usize::from(slice.quantity);
                let input = usize::from(slice.input_offset);
                let batch = usize::from(slice.batch_offset);
                match (&result, &mut values[slice.input]) {
                    (NorthwardReadResult::Coils(source), NorthwardReadResult::Coils(target)) => {
                        target[input..input + count].copy_from_slice(&source[batch..batch + count])
                    }
                    (
                        NorthwardReadResult::Registers(source),
                        NorthwardReadResult::Registers(target),
                    ) => {
                        target[input..input + count].copy_from_slice(&source[batch..batch + count])
                    }
                    _ => {
                        return Err(DriverError::CodecError(
                            "Modbus original function changed its address space".into(),
                        ))
                    }
                }
                received[slice.input] = Some(received_at);
            }
        }
        lease.complete();
        // Publish only complete admitted logical fields. Any failed PDU returns before projection,
        // so default buffer initialization cannot escape as a fabricated false/zero observation.
        for (index, point) in compiled.points.iter().enumerate() {
            let timestamp = received[index].ok_or_else(|| {
                DriverError::CodecError("Modbus plan did not cover an original field".into())
            })?;
            let heap_bytes = match &values[index] {
                NorthwardReadResult::Coils(_) => 0,
                NorthwardReadResult::Registers(words) => {
                    value_codec::projection_heap_bytes(point.wire_data_type(), words.len())?
                }
            };
            output.project(point.id, heap_bytes, |expected| {
                let value = match &values[index] {
                    NorthwardReadResult::Coils(bits) => {
                        if bits.len() != 1 {
                            return Err(DriverError::ConfigurationError(
                                "Modbus scalar coil point requires quantity=1".into(),
                            ));
                        }
                        ValueCodec::wire_to_logical_value(
                            &NGValue::Boolean(bits[0]),
                            point.wire_data_type(),
                            point.logical_data_type(),
                            &point.transform,
                        )?
                    }
                    NorthwardReadResult::Registers(words) => value_codec::decode(
                        words,
                        point.wire_data_type(),
                        point.logical_data_type(),
                        Layout {
                            byte_order: self.inner.config.byte_order.into(),
                            word_order: self.inner.config.word_order.into(),
                        },
                        &point.transform,
                    )?,
                };
                Ok(Some(PointSample::observed(
                    point.id,
                    Arc::clone(&expected.point_key),
                    value,
                    timestamp,
                )))
            })?;
        }
        Ok(output)
    }
}

#[async_trait]
impl SouthwardHandle for ModbusHandle {
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        if matches!(&request, ControlBindingRequest::Action { parameters, .. } if parameters.len() > self.inner.config.max_planning_inputs)
        {
            return Err(DriverError::ResourceExhausted {
                resource: "Modbus original action parameters".into(),
            });
        }
        control::resolve(
            authority_id,
            request,
            self.inner.config.byte_order,
            self.inner.config.word_order,
        )
    }

    fn collection_group_key(&self, device: &dyn RuntimeDevice) -> Option<CollectionGroupKey> {
        device
            .downcast_ref::<ModbusDevice>()
            .map(|d| CollectionGroupKey::from_u64(Self::KIND_MODBUS_SLAVE, d.slave_id as u64))
    }

    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        match &self.inner.config.connection {
            // TCP: allow up to 8 slave-groups in-flight simultaneously.
            // One attempt-scoped connection serializes whole logical groups; queued
            // group admission is bounded by maxPendingOperations.
            ModbusConnection::Tcp { .. } => CollectorConcurrencyProfile::concurrent(8),
            // RTU: strictly serial (shared half-duplex serial bus).
            ModbusConnection::Rtu { .. } => CollectorConcurrencyProfile::serial(),
        }
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        self.connection
            .load()
            .as_ref()
            .map(|_| SessionCapabilities {
                pdu_bytes: self
                    .inner
                    .config
                    .max_collection_bytes
                    .min(u32::MAX as usize) as u32,
                max_items_per_request: u32::from(self.inner.config.max_batch_registers),
                ..SessionCapabilities::static_default()
            })
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        let plan = self.compile_group(items, plan_key, budget)?;
        Ok(plan)
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan.downcast_ref::<CompiledModbusPlan>().ok_or_else(|| {
            DriverError::ConfigurationError("Unexpected compiled Modbus plan".into())
        })?;
        let output = context.run(self.execute_group(compiled, &context)).await?;
        output.finish(Utc::now())
    }

    async fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let authorization = context.target();
        if i32::from(authorization.channel_id) != self.inner.id
            || i32::from(authorization.device_id) != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "Control context does not own this driver/device route".into(),
            ));
        }
        let actual = self.resolve_control_binding(
            authorization.binding.authority_id,
            ControlBindingRequest::Action {
                device: device.as_ref(),
                action: action.as_ref(),
                parameters: &parameters,
            },
        )?;
        if !authorization.binding.covers(&actual) {
            return Err(DriverError::InvalidStateError(
                "Control authorization does not cover the current physical write plan".into(),
            ));
        }

        let device = device.downcast_ref::<ModbusDevice>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimeDevice is not ModbusDevice".into())
        })?;
        let plans = control::prepare_action(
            &parameters,
            self.inner.config.byte_order,
            self.inner.config.word_order,
        )?;
        self.dispatch_writes(
            Slave(device.slave_id),
            plans,
            context,
            ControlSendPhase::Action,
        )
        .await
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let authorization = context.target();
        if i32::from(authorization.channel_id) != self.inner.id
            || i32::from(authorization.device_id) != device.id()
            || device.channel_id() != self.inner.id
        {
            return Err(DriverError::InvalidStateError(
                "Control context does not own this driver/device route".into(),
            ));
        }
        let actual = self.resolve_control_binding(
            authorization.binding.authority_id,
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value,
            },
        )?;
        if !authorization.binding.covers(&actual) {
            return Err(DriverError::InvalidStateError(
                "Control authorization does not cover the current physical write plan".into(),
            ));
        }

        let device = device.downcast_ref::<ModbusDevice>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimeDevice is not ModbusDevice".into())
        })?;
        let point = point.downcast_ref::<ModbusPoint>().ok_or_else(|| {
            DriverError::ConfigurationError("RuntimePoint is not ModbusPoint".into())
        })?;
        let plan = control::prepare_point(
            point,
            value,
            self.inner.config.byte_order,
            self.inner.config.word_order,
        )?;
        self.dispatch_writes(
            Slave(device.slave_id),
            vec![plan],
            context,
            ControlSendPhase::ParameterWrite,
        )
        .await
    }
}

enum NorthwardReadResult {
    Coils(Vec<bool>),
    Registers(Vec<u16>),
}
