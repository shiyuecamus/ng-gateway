//! One-register Modbus consumer for the public SDK installation journey.

use chrono::Utc;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::{
        binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    key::SnapshotScope,
    sample::PointSample,
    value::{data_type::DataType, range::NumericBound, NGValue},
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
        model::{
            ActionModel, ChannelModel, ConnectionPolicy, DeviceModel, PointModel,
            SouthwardInitContext,
        },
        supervised::SouthwardHandle,
        transport::{stream::MeteredStream, SouthwardTransportMeter},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        CollectItem, DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter,
        RuntimePoint,
    },
    supervision::{
        converter::SouthwardModelConverter,
        protocol::{Connector, RunOutcome, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
    transform::Transform,
    ui_schema::{ControlRestriction, DriverSchemas, Field, Node, RuleValue, Rules, UiDataType},
};
use serde::Deserialize;
use serde_json::json;
use std::{alloc::Layout, mem, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    sync::Semaphore,
    time::{timeout, timeout_at},
};
use tokio_modbus::{
    client::{tcp, Context},
    prelude::{Client, Reader, Slave},
    Request, Response,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    endpoint: SocketAddr,
}
impl DriverConfig for Settings {}

#[derive(Debug)]
struct Channel(ChannelModel, Settings);

impl RuntimeChannel for Channel {
    fn id(&self) -> i32 {
        self.0.id
    }
    fn name(&self) -> &str {
        &self.0.name
    }
    fn driver_id(&self) -> i32 {
        self.0.driver_id
    }
    fn collection_type(&self) -> CollectionType {
        self.0.collection_type
    }
    fn report_type(&self) -> ReportType {
        self.0.report_type
    }
    fn period(&self) -> Option<u32> {
        self.0.period
    }
    fn status(&self) -> Status {
        self.0.status
    }
    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.0.connection_policy
    }
    fn config(&self) -> &dyn DriverConfig {
        &self.1
    }
}

#[derive(Debug)]
struct Device(DeviceModel, u8);

impl RuntimeDevice for Device {
    fn id(&self) -> i32 {
        self.0.id
    }
    fn device_name(&self) -> &str {
        &self.0.device_name
    }
    fn device_type(&self) -> &str {
        &self.0.device_type
    }
    fn channel_id(&self) -> i32 {
        self.0.channel_id
    }
    fn status(&self) -> Status {
        self.0.status
    }
}

#[derive(Debug)]
struct Point(PointModel, u16, SnapshotScope);

impl RuntimePoint for Point {
    fn id(&self) -> i32 {
        self.0.id
    }
    fn device_id(&self) -> i32 {
        self.0.device_id
    }
    fn name(&self) -> &str {
        &self.0.name
    }
    fn key(&self) -> &str {
        &self.0.key
    }
    fn r#type(&self) -> DataPointType {
        self.0.r#type
    }
    fn snapshot_scope(&self) -> SnapshotScope {
        self.2
    }
    fn data_type(&self) -> DataType {
        self.0.data_type
    }
    fn access_mode(&self) -> AccessMode {
        self.0.access_mode
    }
    fn unit(&self) -> Option<&str> {
        self.0.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.0.min_value
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.0.max_value
    }
    fn transform(&self) -> &Transform {
        &self.0.transform
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unit {
    unit: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    address: u16,
    scope: Option<SnapshotScope>,
}

#[derive(Default)]
struct Configuration;

impl SouthwardModelConverter for Configuration {
    fn convert_runtime_channel(
        &self,
        mut model: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let settings: Settings = serde_json::from_value(mem::take(&mut model.driver_config))
            .map_err(|error| invalid(error.to_string()))?;
        model.connection_policy.validate()?;
        if settings.endpoint.port() == 0 {
            return Err(invalid(
                "Modbus TCP requires a nonzero port and connection timeout",
            ));
        }
        Ok(Arc::new(Channel(model, settings)))
    }

    fn convert_runtime_device(
        &self,
        mut model: DeviceModel,
    ) -> DriverResult<Arc<dyn RuntimeDevice>> {
        let config = model
            .driver_config
            .take()
            .ok_or_else(|| invalid("Modbus unit is required"))?;
        let unit: Unit =
            serde_json::from_value(config).map_err(|error| invalid(error.to_string()))?;
        if unit.unit == 0 {
            return Err(invalid("Modbus broadcasts are outside this fixture"));
        }
        Ok(Arc::new(Device(model, unit.unit)))
    }

    fn convert_runtime_point(&self, mut model: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let register: Register = serde_json::from_value(mem::take(&mut model.driver_config))
            .map_err(|error| invalid(error.to_string()))?;
        // A single register can be widened exactly for fractional engineering limits.
        // Neither scaling nor rounding is part of this consumer's wire contract.
        let widened = Transform {
            transform_data_type: Some(DataType::Float64),
            ..Transform::default()
        };
        if model.data_type != DataType::UInt16
            || (model.transform != Transform::default() && model.transform != widened)
        {
            return Err(invalid(
                "Expected a UInt16 register with at most an exact Float64 widening",
            ));
        }
        let scope = register.scope.unwrap_or(match model.r#type {
            DataPointType::Telemetry => SnapshotScope::Telemetry,
            DataPointType::Attribute => SnapshotScope::ClientAttribute,
        });
        if (scope == SnapshotScope::Telemetry) != (model.r#type == DataPointType::Telemetry) {
            return Err(invalid("register scope and category disagree"));
        }
        Ok(Arc::new(Point(model, register.address, scope)))
    }

    fn convert_runtime_action(&self, _: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        Err(invalid("This reference driver exposes point writes"))
    }
}

fn invalid(message: impl Into<String>) -> DriverError {
    DriverError::ConfigurationError(message.into())
}

struct RegisterReader {
    channel: Arc<Channel>,
    transport: Arc<dyn SouthwardTransportMeter>,
    budget: ByteBudget,
}

struct RegisterSession(Arc<RegisterHandle>);

struct RegisterHandle {
    channel: Arc<Channel>,
    transport: Arc<dyn SouthwardTransportMeter>,
    budget: ByteBudget,
    one_attempt: Semaphore,
    stop: CancellationToken,
}

#[derive(Debug)]
struct CompiledRegisterItem {
    unit: u8,
    point_id: i32,
    address: u16,
    widen: bool,
}

#[derive(Debug)]
struct CompiledRegisterPlan {
    cache_key: CollectionPlanCacheKey,
    devices: Box<[(i32, Arc<str>)]>,
    reads: Box<[CompiledRegisterItem]>,
    lease: ByteLease,
}

impl Point {
    fn for_device<'a>(
        channel_id: i32,
        device: &dyn RuntimeDevice,
        point: &'a dyn RuntimePoint,
    ) -> DriverResult<(u8, &'a Point)> {
        let device = device
            .downcast_ref::<Device>()
            .ok_or_else(|| invalid("Unexpected Modbus unit"))?;
        let point = point
            .downcast_ref::<Point>()
            .ok_or_else(|| invalid("Unexpected Modbus register"))?;
        if device.channel_id() != channel_id || device.id() != point.device_id() {
            return Err(invalid("The register is outside the device route"));
        }
        Ok((device.1, point))
    }
}

impl CompiledRegisterPlan {
    fn compile(
        channel_id: i32,
        items: &[CollectItem],
        cache_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        let denied = || DriverError::DataAdmission;
        let arc_header = Layout::new::<[usize; 2]>();
        let (owner, _) = arc_header
            .extend(Layout::new::<Self>())
            .map_err(|_| denied())?;
        let mut retained = owner.pad_to_align().size();
        let mut count = 0usize;
        for (device, points) in items {
            count = count
                .checked_add(points.iter().filter(|p| p.readable()).count())
                .ok_or_else(denied)?;
            let (name, _) = arc_header
                .extend(Layout::for_value(device.device_name()))
                .map_err(|_| denied())?;
            retained = retained
                .checked_add(mem::size_of::<(i32, Arc<str>)>())
                .and_then(|total| total.checked_add(name.pad_to_align().size()))
                .ok_or_else(denied)?;
        }
        let storage = Layout::array::<CompiledRegisterItem>(count).map_err(|_| denied())?;
        let lease = budget
            .reserve(retained.checked_add(storage.size()).ok_or_else(denied)?)
            .ok_or_else(denied)?;
        let mut devices = Vec::new();
        let mut reads = Vec::new();
        devices
            .try_reserve_exact(items.len())
            .map_err(|_| denied())?;
        reads.try_reserve_exact(count).map_err(|_| denied())?;
        for (device, points) in items {
            devices.push((device.id(), Arc::from(device.device_name())));
            for point in points.iter().filter(|point| point.readable()) {
                let (unit, point) = Point::for_device(channel_id, device.as_ref(), point.as_ref())?;
                if reads.len() == count {
                    return Err(denied());
                }
                reads.push(CompiledRegisterItem {
                    unit,
                    point_id: point.id(),
                    address: point.1,
                    widen: point.logical_data_type() == DataType::Float64,
                });
            }
        }
        if reads.len() != count {
            return Err(denied());
        }
        Ok(Arc::new(Self {
            cache_key,
            devices: devices.into_boxed_slice(),
            reads: reads.into_boxed_slice(),
            lease,
        }))
    }
}

impl CompiledProtocolPlan for CompiledRegisterPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

#[async_trait::async_trait]
impl Connector for RegisterReader {
    type InitContext = SouthwardInitContext;
    type Handle = RegisterHandle;
    type Session = RegisterSession;

    async fn new(context: Self::InitContext) -> DriverResult<Self> {
        let channel = context
            .runtime_channel
            .downcast_arc::<Channel>()
            .map_err(|_| invalid("Unexpected Modbus channel"))?;
        Ok(Self {
            channel,
            transport: context.transport_meter,
            budget: context.allocation_budget,
        })
    }

    async fn connect(&self, context: SessionContext) -> DriverResult<RegisterSession> {
        let handle = Arc::new(RegisterHandle {
            channel: Arc::clone(&self.channel),
            transport: Arc::clone(&self.transport),
            budget: self.budget.clone(),
            one_attempt: Semaphore::new(1),
            stop: context.cancel,
        });
        Ok(RegisterSession(handle))
    }

    fn classify_error(&self, _: FailurePhase, error: &DriverError) -> FailureKind {
        match error {
            DriverError::ConfigurationError(_) => FailureKind::Fatal,
            _ => FailureKind::Retryable,
        }
    }
}

#[async_trait::async_trait]
impl Session for RegisterSession {
    type Handle = RegisterHandle;
    type Error = DriverError;

    fn handle(&self) -> &Arc<RegisterHandle> {
        &self.0
    }

    async fn init(&mut self, _: &SessionContext) -> DriverResult<()> {
        let connected = self.0.connection(1).await?;
        drop(connected);
        Ok(())
    }

    async fn run(&mut self, context: SessionContext) -> DriverResult<RunOutcome> {
        context.cancel.cancelled().await;
        Ok(RunOutcome::Disconnected)
    }

    async fn shutdown(&mut self) -> DriverResult<()> {
        self.0.stop.cancel();
        let _lease = self
            .0
            .one_attempt
            .acquire()
            .await
            .map_err(|_| DriverError::ServiceUnavailable)?;
        Ok(())
    }
}

impl RegisterHandle {
    async fn connection(&self, unit: u8) -> DriverResult<Context> {
        let local = Duration::from_millis(self.channel.0.connection_policy.connect_timeout_ms);
        let socket = timeout(local, TcpStream::connect(self.channel.1.endpoint))
            .await
            .map_err(|_| DriverError::Timeout(local))?
            .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        Ok(tcp::attach_slave(
            MeteredStream::new(socket, Arc::clone(&self.transport)),
            Slave(unit),
        ))
    }
}

#[async_trait::async_trait]
impl SouthwardHandle for RegisterHandle {
    fn resolve_control_binding(
        &self,
        authority: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        let ControlBindingRequest::Point {
            device,
            point,
            value,
        } = request
        else {
            return Err(invalid("This reference driver exposes point writes"));
        };
        let (unit, point) = Point::for_device(self.channel.id(), device, point)?;
        if !point.writable() || !matches!(value, NGValue::UInt16(_)) {
            return Err(invalid(
                "Expected a writable UInt16 Modbus holding register",
            ));
        }
        let start = u64::from(point.1);
        Ok(ControlBinding {
            authority_id: authority,
            footprints: vec![ControlFootprint::Range {
                space: format!("modbus:unit:{unit}:holding-registers"),
                start,
                end_exclusive: start + 1,
            }],
            requires_termination: false,
            requires_release: false,
        })
    }

    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        Some(SessionCapabilities {
            max_items_per_request: 1,
            max_in_flight_requests: 1,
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
        CompiledRegisterPlan::compile(self.channel.id(), items, plan_key, budget)
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan
            .downcast_ref::<CompiledRegisterPlan>()
            .ok_or_else(|| invalid("Unexpected compiled Modbus plan"))?;
        let _attempt = self
            .one_attempt
            .try_acquire()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        let _native = self
            .budget
            .reserve(4096)
            .ok_or(DriverError::DataAdmission)?;
        let collect = async {
            let mut output = CollectionOutput::new(
                &context,
                compiled
                    .devices
                    .iter()
                    .map(|(id, name)| (*id, name.as_ref())),
                0,
            )?;
            for item in compiled.reads.iter() {
                let mut stream = self.connection(item.unit).await?;
                let words = stream
                    .read_holding_registers(item.address, 1)
                    .await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
                let [value] = words.as_slice() else {
                    return Err(DriverError::ExecutionError(
                        "Invalid register count from peer".into(),
                    ));
                };
                let observed = Utc::now();
                output.project(item.point_id, 0, |expected| {
                    Ok(Some(PointSample::observed(
                        item.point_id,
                        Arc::clone(&expected.point_key),
                        if item.widen {
                            NGValue::Float64(f64::from(*value))
                        } else {
                            NGValue::UInt16(*value)
                        },
                        observed,
                    )))
                })?;
            }
            output.finish(Utc::now())
        };
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(DriverError::ServiceUnavailable),
            result = context.run(collect) => result,
        }
    }

    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(invalid("This reference driver exposes point writes"))
    }

    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let grant = context.target();
        let binding = self.resolve_control_binding(
            grant.binding.authority_id,
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value,
            },
        )?;
        if i32::from(grant.channel_id) != self.channel.id()
            || i32::from(grant.device_id) != device.id()
            || !grant.binding.covers(&binding)
        {
            return Err(DriverError::InvalidStateError(
                "Grant does not cover this register".into(),
            ));
        }
        let NGValue::UInt16(value) = value else {
            return Err(invalid("Expected UInt16"));
        };
        let (unit, point) = Point::for_device(self.channel.id(), device.as_ref(), point.as_ref())?;
        let _attempt = self
            .one_attempt
            .try_acquire()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        let _native = self
            .budget
            .reserve(4096)
            .ok_or(DriverError::DataAdmission)?;
        let mut stream = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = context.cancellation().cancelled() => return Err(DriverError::ServiceUnavailable),
            result = timeout_at(context.deadline().into(), self.connection(unit)) =>
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))??,
        };
        context
            .before_send(ControlSendPhase::ParameterWrite)
            .await?;
        let reply = tokio::select! {
            biased;
            _ = self.stop.cancelled() => None,
            _ = context.cancellation().cancelled() => None,
            result = timeout_at(context.deadline().into(), stream.call(Request::WriteSingleRegister(point.1, *value))) =>
                result.ok(),
        };
        let outcome = match reply {
            Some(Ok(Ok(Response::WriteSingleRegister(address, written))))
                if address == point.1 && written == *value =>
            {
                ControlOutcome::ServiceAccepted { response: None }
            }
            Some(Ok(Err(rejected))) => ControlOutcome::ProtocolRejected {
                evidence: json!({ "exception": rejected.to_string() }),
            },
            _ => ControlOutcome::Indeterminate {
                reason: "No exact Modbus write echo arrived".into(),
                evidence: None,
            },
        };
        Ok(outcome)
    }
}

fn required_field(path: &str, label: &str, data_type: UiDataType) -> Node {
    Node::Field(Box::new(Field {
        path: path.into(),
        label: ng_gateway_sdk::ui_text!(label),
        data_type,
        default_value: None,
        order: None,
        ui: None,
        rules: Some(Rules {
            required: Some(RuleValue::Value(true)),
            ..Rules::default()
        }),
        when: None,
    }))
}

fn metadata() -> DriverSchemas {
    DriverSchemas {
        channel: vec![required_field(
            "endpoint",
            "TCP address",
            UiDataType::String,
        )],
        device: vec![required_field("unit", "Unit", UiDataType::Integer)],
        point: vec![required_field(
            "address",
            "Holding register",
            UiDataType::Integer,
        )],
        action: vec![],
        control_restriction: Some(ControlRestriction::PointsOnly),
    }
}

ng_gateway_sdk::ng_driver_factory!(
    name = "Independent Modbus Consumer",
    description = "Reads and writes one holding register through the public SDK",
    driver_type = "foundation-reference-modbus",
    component = RegisterReader,
    metadata_fn = metadata,
    model_convert = Configuration
);

#[cfg(test)]
mod admission {
    use super::{
        json, mem, AccessMode, Arc, ByteBudget, CollectItem, CollectionPlanCacheKey,
        CompiledRegisterItem, CompiledRegisterPlan, DataPointType, DataType, Device, DeviceModel,
        DriverError, Point, PointModel, RuntimePoint, SessionCapabilities, SnapshotScope, Status,
        Transform,
    };
    use ng_gateway_models::generation::{ActivationGeneration, SessionGeneration};
    use std::error::Error;

    #[test]
    fn one_plan_owns_one_exact_charge_until_the_last_reference() -> Result<(), Box<dyn Error>> {
        let device = Device(
            DeviceModel {
                id: 1,
                channel_id: 3,
                device_name: "meter".to_owned(),
                device_type: "test".to_owned(),
                status: Status::Enabled,
                driver_config: None,
            },
            7,
        );
        let point: Arc<dyn RuntimePoint> = Arc::new(Point(
            PointModel {
                id: 2,
                device_id: 1,
                name: "value".to_owned(),
                key: "value".to_owned(),
                r#type: DataPointType::Telemetry,
                data_type: DataType::UInt16,
                access_mode: AccessMode::Read,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                driver_config: json!({}),
            },
            0,
            SnapshotScope::Telemetry,
        ));
        let items: [CollectItem; 1] = [(Arc::new(device), Arc::from([point]))];
        let key = CollectionPlanCacheKey {
            activation_generation: ActivationGeneration::initial(),
            session_generation: SessionGeneration::initial(),
            capabilities: SessionCapabilities::static_default(),
            concurrency_profile: 1,
        };
        let word = mem::size_of::<usize>();
        let retained = mem::size_of::<CompiledRegisterPlan>()
            + 4 * word
            + mem::size_of::<(i32, Arc<str>)>()
            + 5usize.next_multiple_of(word)
            + mem::size_of::<CompiledRegisterItem>();
        let base = ByteBudget::control_bytes()?;
        let short = ByteBudget::try_new(base + retained - 1)?;
        assert!(matches!(
            CompiledRegisterPlan::compile(3, &items, key, &short),
            Err(DriverError::DataAdmission)
        ));
        assert_eq!(short.used_bytes(), base);
        let exact = ByteBudget::try_new(base + retained)?;
        assert!(CompiledRegisterPlan::compile(4, &items, key, &exact).is_err());
        assert_eq!(exact.used_bytes(), base);
        let plan = CompiledRegisterPlan::compile(3, &items, key, &exact)?;
        assert_eq!(plan.retained_bytes(), retained);
        let held = Arc::clone(&plan);
        drop(plan);
        assert_eq!(exact.used_bytes(), base + retained);
        drop(held);
        assert_eq!(exact.used_bytes(), base);
        Ok(())
    }
}
