//! One attempt-scoped bus shared by validated collection plans and SDK supervision.

use crate::{
    bus::Bus,
    error::Error,
    types::{Cjt188Channel, Cjt188Device, Cjt188Point},
    value_codec,
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use ng_gateway_sdk::sample::time::SourceTimeStatus;
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionOutcome},
    control::{ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    sample::{QualityValidity, RawQuality, TimeQuality},
    southward::{
        supervised::SouthwardHandle, types::DataPointType, CollectItem, RuntimeAction,
        RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::protocol::ReconnectHandle,
    value::NGValue,
};
use ng_proto_cjt188::{
    error::Error as NativeError, identity::Di, record::Value, request::Read, value::State,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

struct BusHandle(Arc<dyn Bus>);
/// Data-plane owner; the SDK attempt publishes and retires its only native bus.
pub struct Cjt188Handle {
    channel: Arc<Cjt188Channel>,
    bus: ArcSwapOption<BusHandle>,
    reconnect: OnceLock<ReconnectHandle>,
}
impl Cjt188Handle {
    /// Construct runtime ownership without opening a transport.
    pub fn new(channel: Arc<Cjt188Channel>) -> Self {
        Self {
            channel,
            bus: ArcSwapOption::from(None),
            reconnect: OnceLock::new(),
        }
    }
    /// Publish only a connector-created attempt owner.
    pub(crate) fn attach_session(&self, bus: Arc<dyn Bus>) {
        self.bus.store(Some(Arc::new(BusHandle(bus))));
    }
    /// Withdraw the owner before shutdown cancels and joins its active transport lease.
    pub(crate) fn detach_session(&self) {
        self.bus.store(None);
    }
    /// Store the supervisor's reconnect capability.
    pub(crate) fn set_reconnect(&self, reconnect: ReconnectHandle) {
        let _ = self.reconnect.set(reconnect);
    }
    fn bus(&self) -> DriverResult<Arc<dyn Bus>> {
        self.bus
            .load()
            .as_ref()
            .map(|bus| Arc::clone(&bus.0))
            .ok_or(DriverError::ServiceUnavailable)
    }
    fn on_bus_error(&self, error: &Error) {
        if !matches!(
            error,
            Error::AdmissionExpired
                | Error::AdmissionCancelled
                | Error::Capacity
                | Error::Native(NativeError::Rejected { .. })
        ) {
            if let Some(reconnect) = self.reconnect.get() {
                let _ = reconnect.try_request_reconnect("cjt188 native transport lease retired");
            }
        }
    }
    /// Qualify every configured device and point before connector transport creation.
    pub(crate) fn validate_topology(
        channel: &Cjt188Channel,
        devices: &[Arc<dyn RuntimeDevice>],
        points: &HashMap<i32, Vec<Arc<dyn RuntimePoint>>>,
    ) -> DriverResult<()> {
        for runtime in devices {
            let device = runtime
                .downcast_ref::<Cjt188Device>()
                .ok_or_else(|| invalid("device has another driver type"))?;
            if device.channel_id != channel.id {
                return Err(invalid("device belongs to another channel"));
            }
            if let Some(points) = points.get(&device.id) {
                for point in points {
                    Self::read(channel, device, point.as_ref())?;
                }
            } else {
                device.address_struct()?;
            }
        }
        Ok(())
    }
    fn read(
        channel: &Cjt188Channel,
        device: &Cjt188Device,
        runtime: &dyn RuntimePoint,
    ) -> DriverResult<Read> {
        let point = runtime
            .downcast_ref::<Cjt188Point>()
            .ok_or_else(|| invalid("point has another driver type"))?;
        if point.device_id != device.id {
            return Err(invalid("point belongs to another device"));
        }
        let read = Read::new(
            channel.config.profile.into(),
            device.meter_type,
            device.address_struct()?,
            Di(point.di),
        )
        .map_err(|error| invalid(&error.to_string()))?;
        let field = read
            .schema()
            .fields()
            .iter()
            .find(|field| field.key == point.field_key)
            .ok_or_else(|| invalid("field_key is not in the qualified complete record"))?;
        value_codec::validate(point, *field, channel.config.source_utc_offset_minutes)?;
        Ok(read)
    }
}
#[async_trait]
impl SouthwardHandle for Cjt188Handle {
    fn resolve_control_binding(
        &self,
        authority_id: ng_gateway_sdk::control_binding::PhysicalAuthorityId,
        request: ng_gateway_sdk::control::ControlBindingRequest<'_>,
    ) -> DriverResult<ng_gateway_sdk::control_binding::ControlBinding> {
        crate::control::resolve(authority_id, request)
    }
    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let data = context
            .run(async {
                if items.len() != 1 {
                    return Err(invalid(
                        "CJ/T188 collection requires exactly one configured device",
                    ));
                }
                let (runtime, points) = &items[0];
                let device = runtime
                    .downcast_ref::<Cjt188Device>()
                    .ok_or_else(|| invalid("device has another driver type"))?;
                let mut groups: BTreeMap<u16, (Read, Vec<&Cjt188Point>)> = BTreeMap::new();
                for runtime in points.iter() {
                    let read = Self::read(&self.channel, device, runtime.as_ref())?;
                    let point = runtime
                        .downcast_ref::<Cjt188Point>()
                        .ok_or_else(|| invalid("point has another driver type"))?;
                    groups
                        .entry(point.di)
                        .or_insert_with(|| (read, Vec::new()))
                        .1
                        .push(point);
                }
                let bus = self.bus()?;
                let mut telemetry = Vec::with_capacity(points.len());
                let mut attributes = Vec::new();
                for (read, points) in groups.into_values() {
                    let duration = context.timeout(Duration::from_millis(
                        self.channel.connection_policy.read_timeout_ms.max(1),
                    ))?;
                    let observation = match bus
                        .read(
                            read,
                            Instant::now() + duration,
                            context.cancellation().clone(),
                        )
                        .await
                    {
                        Ok(observation) => observation,
                        Err(error) => {
                            self.on_bus_error(&error);
                            return Err(error.into());
                        }
                    };
                    let offset = self.channel.config.source_utc_offset_minutes;
                    let clock_field = observation.record.field("datetime").or_else(|| observation.record.field("freeze_datetime"));
                    let (source_time, source_time_status) = match clock_field.map(|field| field.state) {
                        Some(State::Present(Value::Calendar(calendar))) => match offset {
                            Some(minutes) => match crate::time::project(calendar, Some(minutes)) {
                                Ok(time) => (Some(time), SourceTimeStatus::Provided),
                                Err(error) => {
                                    tracing::warn!(%error, "CJT188 source calendar cannot be projected; retaining the value and raw clock evidence");
                                    (None, SourceTimeStatus::Invalid)
                                }
                            },
                            None => (None, SourceTimeStatus::Uninterpreted),
                        },
                        Some(State::Faulty) => (None, SourceTimeStatus::Invalid),
                        _ => (None, SourceTimeStatus::NotProvided),
                    };
                    let status = observation.record.field("status");
                    for point in points {
                        let field = observation
                            .record
                            .field(&point.field_key)
                            .ok_or_else(|| invalid("admitted field is missing"))?;
                        let mut sample =
                            value_codec::sample(point, field, observation.received_at, offset)?
                                .with_source_time(source_time);
                        sample.source_time_status = source_time_status;
                        if sample.source_quality.raw.is_none() {
                            if let Some(status) = status {
                                sample.source_quality.raw = Some(RawQuality {
                                    protocol: Arc::from(format!(
                                        "cjt188:{:?}:ST",
                                        read.schema().profile()
                                    )),
                                    bytes: Arc::from(status.raw.as_ref()),
                                    bit_len: 16,
                                });
                            }
                        }
                        if let Some(clock_field) = clock_field {
                            sample.time_quality = Some(TimeQuality {
                                validity: if source_time_status == SourceTimeStatus::Invalid { QualityValidity::Invalid } else { QualityValidity::Unknown },
                                clock_failure: None,
                                clock_not_synchronized: None,
                                leap_seconds_known: None,
                                summer_time: None,
                                substituted: None,
                                accuracy: None,
                                raw: Some(RawQuality { protocol: Arc::from("cjt188/calendar"), bytes: Arc::from(clock_field.raw.as_ref()), bit_len: (clock_field.raw.len() * 8) as u16 }),
                            });
                        }
                        match point.r#type {
                            DataPointType::Telemetry => telemetry.push(sample),
                            DataPointType::Attribute => attributes.push(sample),
                        }
                    }
                }
                let mut data = Vec::with_capacity(2);
                if !telemetry.is_empty() {
                    data.push(NorthwardData::Telemetry(TelemetryData::new(
                        device.id,
                        device.device_name.clone(),
                        telemetry,
                    )));
                }
                if !attributes.is_empty() {
                    data.push(NorthwardData::Attributes(
                        AttributeData::new_client_attributes(
                            device.id,
                            device.device_name.clone(),
                            attributes,
                        ),
                    ));
                }
                Ok(data)
            })
            .await?;
        CollectionOutcome::from_data(&context, data)
    }
    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ConfigurationError(
            "CJ/T188 qualified driver profile does not implement downlink services".into(),
        ))
    }
    async fn write_point(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimePoint>,
        _: &NGValue,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(DriverError::ConfigurationError(
            "CJ/T188 qualified driver profile does not implement downlink services".into(),
        ))
    }
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ConfigurationError(format!("CJ/T188 topology: {reason}"))
}
