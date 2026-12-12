//! One attempt-scoped bus shared by validated collection plans and SDK supervision.

use crate::{
    bus::Bus,
    control,
    error::Error,
    time::project,
    types::{Cjt188Channel, Cjt188Device, Cjt188Point},
    value_codec::{self, PreparedSample, RawEvidence},
};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, PhysicalAuthorityId},
    sample::{time::SourceTimeStatus, QualityValidity, TimeQuality},
    value::{text::BoundedText, NGValue},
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
        supervised::SouthwardHandle, CollectItem, RuntimeAction, RuntimeDevice, RuntimeParameter,
        RuntimePoint,
    },
    supervision::protocol::ReconnectHandle,
};
use ng_proto_cjt188::{
    error::Error as NativeError,
    identity::{Di, Profile},
    record::Value,
    request::Read,
    value::State,
};
use std::{
    collections::HashMap,
    ops::Range,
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
#[derive(Debug)]
struct CompiledCjt188Group {
    read: Read,
    points: Range<usize>,
}

#[derive(Debug)]
struct CompiledCjt188Plan {
    cache_key: CollectionPlanCacheKey,
    device_id: i32,
    device_name: Arc<str>,
    groups: Box<[CompiledCjt188Group]>,
    points: Box<[Arc<Cjt188Point>]>,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledCjt188Plan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

#[async_trait]
impl SouthwardHandle for Cjt188Handle {
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        control::resolve(authority_id, request)
    }
    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        self.bus.load().as_ref().map(|_| SessionCapabilities {
            pdu_bytes: 256,
            max_items_per_request: 1,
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
        if items.len() != 1 {
            return Err(invalid(
                "CJ/T188 collection requires exactly one configured device",
            ));
        }
        let (runtime, points) = &items[0];
        let device = runtime
            .downcast_ref::<Cjt188Device>()
            .ok_or_else(|| invalid("device has another driver type"))?;
        let count = points.len();
        let fixed = PlanLayout::shared::<CompiledCjt188Plan>()
            .shared_slice::<u8>(runtime.device_name().len())
            .array::<Arc<Cjt188Point>>(count);
        // Sort by DI and original position so aliases retain their configured order.
        let scratch = fixed.array::<(usize, Arc<Cjt188Point>, Read)>(count);
        let mut lease = scratch.reserve(budget)?;
        let mut ordered = Vec::with_capacity(count);
        for (ordinal, runtime_point) in points.iter().enumerate() {
            let read = Self::read(&self.channel, device, runtime_point.as_ref())?;
            let point = Arc::clone(runtime_point)
                .downcast_arc::<Cjt188Point>()
                .map_err(|_| invalid("point has another driver type"))?;
            ordered.push((ordinal, point, read));
        }
        ordered.sort_unstable_by_key(|(ordinal, point, _)| (point.di, *ordinal));
        let groups = ordered.chunk_by(|a, b| a.1.di == b.1.di).count();
        let retained = fixed.array::<CompiledCjt188Group>(groups).bytes()?;
        if !lease.grow(retained - fixed.bytes()?) {
            return Err(DriverError::DataAdmission);
        }
        let mut ranges = Vec::with_capacity(groups);
        let mut start = 0;
        for chunk in ordered.chunk_by(|a, b| a.1.di == b.1.di) {
            let end = start + chunk.len();
            ranges.push(CompiledCjt188Group {
                read: chunk[0].2,
                points: start..end,
            });
            start = end;
        }
        let mut points = Vec::with_capacity(count);
        points.extend(ordered.into_iter().map(|(_, point, _)| point));
        let device_name = Arc::from(runtime.device_name());
        lease.shrink_to(retained);
        Ok(Arc::new(CompiledCjt188Plan {
            cache_key: plan_key,
            device_id: device.id,
            device_name,
            groups: ranges.into_boxed_slice(),
            points: points.into_boxed_slice(),
            lease,
        }))
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan
            .downcast_ref::<CompiledCjt188Plan>()
            .ok_or_else(|| invalid("unexpected compiled CJ/T188 plan"))?;
        let mut output = CollectionOutput::new(
            &context,
            [(compiled.device_id, compiled.device_name.as_ref())].into_iter(),
            0,
        )?;
        let output = context
            .run(async {
                let bus = self.bus()?;
                let mut text = BoundedText::default();
                for group in compiled.groups.iter() {
                    let read = group.read;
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
                    let clock_field = observation
                        .record
                        .field("datetime")
                        .or_else(|| observation.record.field("freeze_datetime"));
                    let (source_time, source_time_status) = match clock_field.map(|field| field.state) {
                        Some(State::Present(Value::Calendar(calendar))) => match offset {
                            Some(minutes) => match project(calendar, Some(minutes)) {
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
                    for point in &compiled.points[group.points.clone()] {
                        let field = observation
                            .record
                            .field(&point.field_key)
                            .ok_or_else(|| invalid("admitted field is missing"))?;
                        let prepared =
                            PreparedSample::new(point, field, observation.received_at, offset, &mut text)?;
                        let quality = if prepared.has_raw_quality() {
                            None
                        } else {
                            status.map(|status| RawEvidence {
                                protocol: match read.schema().profile() {
                                    Profile::Standard2004 => "cjt188:Standard2004:ST",
                                    Profile::Standard2018 => "cjt188:Standard2018:ST",
                                    Profile::YiduWaterV12 => "cjt188:YiduWaterV12:ST",
                                },
                                bytes: status.raw.as_ref(),
                                bit_len: 16,
                            })
                        };
                        let clock = clock_field
                            .map(|clock| {
                                Ok::<_, DriverError>(RawEvidence {
                                    protocol: "cjt188/calendar",
                                    bytes: clock.raw.as_ref(),
                                    bit_len: u16::try_from(clock.raw.len() * 8)
                                        .map_err(|_| invalid("calendar bit length overflow"))?,
                                })
                            })
                            .transpose()?;
                        let heap_bytes = prepared
                            .heap_bytes()?
                            .checked_add(quality.as_ref().map_or(Ok(0), RawEvidence::heap_bytes)?)
                            .and_then(|bytes| {
                                bytes.checked_add(
                                    clock.as_ref().map_or(Ok(0), RawEvidence::heap_bytes).ok()?,
                                )
                            })
                            .ok_or_else(|| invalid("sample evidence layout overflow"))?;
                        output.project(point.id, heap_bytes, |expected| {
                            let mut sample = prepared
                                .materialize(Arc::clone(&expected.point_key))?
                                .with_source_time(source_time);
                            sample.source_time_status = source_time_status;
                            if let Some(quality) = quality {
                                sample.source_quality.raw = Some(quality.into());
                            }
                            if let Some(clock) = clock {
                                sample.time_quality = Some(TimeQuality {
                                    validity: if source_time_status == SourceTimeStatus::Invalid {
                                        QualityValidity::Invalid
                                    } else {
                                        QualityValidity::Unknown
                                    },
                                    clock_failure: None,
                                    clock_not_synchronized: None,
                                    leap_seconds_known: None,
                                    summer_time: None,
                                    substituted: None,
                                    accuracy: None,
                                    raw: Some(clock.into()),
                                });
                            }
                            Ok(Some(sample))
                        })?;
                    }
                }
                Ok(output)
            })
            .await?;
        output.finish(Utc::now())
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
