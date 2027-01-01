//! IEC 104 monitoring observations and deliberate isolated interrogations.
//! Each lab association owns one native APCI loop. It never runs the production
//! startup scheduler, declares a command or changes the station's counters.

use crate::{
    connection::{
        interrogation::Completion,
        monitor::{Event, Receiver},
        state::{ConnectionConfig, ConnectionLifecycle},
        Connection, ReceivedAsdu,
    },
    handle::monitoring_quality,
    query::{Input, Target},
    types::Iec104ChannelConfig,
};
use async_trait::async_trait;
use ng_gateway_models::{
    commissioning::{
        Acquisition, Coverage, Entry, EntryKind, Interrogation, ObservedValue, Protocol,
    },
    value::data_type::DataType,
};
use ng_gateway_sdk::{
    admission::ByteLease,
    error::{DriverError, DriverResult},
    southward::commissioning::{
        observation::{Fact, Tap},
        Command, Context, IsolatedTarget, Page, Session,
    },
};
use ng_gateway_southward_transport::isolated;
use ng_proto_iec104::{
    asdu::{Asdu, Identifier},
    interrogation::{Conclusion, Kind},
    monitoring::{Error as MonitoringError, Message, Object, Value},
    time::Source,
};
use serde_json::{json, Value as Json};
use std::{
    collections::VecDeque,
    mem::size_of,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::{sync::Mutex, task::JoinHandle, time};
use tokio_util::sync::CancellationToken;

/// Compact typed representation deferred to the engineering consumer.
#[derive(Clone, Copy)]
pub(crate) struct Signal {
    id: Identifier,
    object: Object,
    received_ms: i64,
}

impl Signal {
    fn from_record(record: &ReceivedAsdu, object: Object) -> Self {
        Self {
            id: record.asdu.identifier,
            object,
            received_ms: record.received_time.timestamp_millis(),
        }
    }

    /// Preserve the raw IEEE bits when a non-finite number has no JSON scalar.
    fn sample(&self) -> (Option<DataType>, Json) {
        match self.object.value {
            Value::Single(v) => (Some(DataType::Boolean), json!(v.state())),
            Value::Double(v) => (Some(DataType::UInt8), json!(u8::from(v.state()))),
            Value::Step { position, .. } => (Some(DataType::Int8), json!(position.position())),
            Value::Bitstring { bits, .. } => (Some(DataType::UInt32), json!(bits)),
            Value::Normalized { value, .. } => (Some(DataType::Float64), json!(f64::from(value))),
            Value::Scaled { value, .. } => (Some(DataType::Int16), json!(value)),
            Value::ShortFloat { bits, .. } => {
                let value = f32::from_bits(bits);
                if value.is_finite() {
                    (Some(DataType::Float32), json!(value))
                } else {
                    (None, json!({"bits":bits}))
                }
            }
            Value::Integrated(v) => (Some(DataType::Int32), json!(v.value())),
            Value::ProtectionSingle { .. }
            | Value::ProtectionStart { .. }
            | Value::ProtectionOutput { .. }
            | Value::PackedStatus { .. } => (None, Json::Null),
        }
    }
}

impl Fact for Signal {
    fn entry(self) -> DriverResult<Entry> {
        let ca = self.id.common_address;
        let ioa = u32::from(self.object.address);
        let type_id = u8::from(self.id.type_id);
        let (data_type, value) = self.sample();
        let source_time = self.object.time.map(|time| match time {
            Source::Partial(t) => format!("CP24:{:02x?}", <[u8; 3]>::from(t)),
            Source::Full(t) => format!("CP56:{:02x?}", <[u8; 7]>::from(t)),
        });
        let unavailable = if self.id.transmission.test || self.id.transmission.negative {
            Some("non_process_observation".into())
        } else if data_type.is_none() {
            Some("unsupported_monitoring_value".into())
        } else {
            None
        };
        Ok(Entry {
            native_id: format!("{ca}:{ioa}:{type_id}"),
            parent: ca.to_string(),
            label: format!("CA {ca} · IOA {ioa} · {:?}", self.id.type_id),
            purpose: EntryKind::Point,
            key: Some(format!("ca{ca}_ioa{ioa}_t{type_id}")),
            data_type,
            unit: None,
            readable: unavailable.is_none(),
            writable: false,
            configuration: json!({"ioa":ioa,"typeId":type_id}),
            sample: Some(ObservedValue {
                value_present: !value.is_null(),
                origin: None,
                value,
                quality: Some(monitoring_quality(self.object.value, self.id.transmission)),
                acquisition: Acquisition::Iec104 {
                    cause: u8::from(self.id.transmission.cause),
                    originator: self.id.originator,
                    negative: self.id.transmission.negative,
                },
                source_time,
                received_ms: u64::try_from(self.received_ms)
                    .map_err(|_| DriverError::DataAdmission)?,
            }),
            unavailable,
        })
    }
}

/// Bind station filtering, the production queue decision and the observation
/// to one window. A lost frame cannot replace the last admitted measurement.
pub(crate) fn observe(tap: &Tap<Signal>, record: &ReceivedAsdu, admitted: bool) {
    let id = record.asdu.identifier;
    tap.offer_frame(
        record.received_at,
        |scope| {
            if id.common_address == 0 || id.common_address == u16::MAX {
                return if admitted {
                    Ok(None)
                } else {
                    Err(DriverError::DataAdmission)
                };
            }
            if scope
                .device
                .as_ref()
                .is_some_and(|v| v.parse::<u16>().ok() != Some(id.common_address))
            {
                return Ok(None);
            }
            if !admitted {
                return Err(DriverError::DataAdmission);
            }
            match Message::try_from((id, record.asdu.raw.as_ref())) {
                Ok(message) => Ok(Some(message)),
                Err(MonitoringError::Type(_)) => Ok(None),
                Err(_) => Err(DriverError::DataAdmission),
            }
        },
        |object| Signal::from_record(record, object),
    );
}

/// A dormant session owns no socket. Only the explicit Open starts the link.
pub(crate) struct Station {
    target: IsolatedTarget,
    connection: ConnectionConfig,
    state: Mutex<Option<Link>>,
}

struct Link {
    session: Arc<Connection>,
    stop: CancellationToken,
    io: Option<JoinHandle<()>>,
    input: Receiver,
    consumed: u64,
    response: Response,
}

/// Each staged observation carries the acceptance-order position of its ASDU.
#[derive(Default)]
struct Response {
    rows: VecDeque<(u64, Signal, ByteLease)>,
    retained: Vec<ByteLease>,
    coverage: Coverage,
    sequence: u64,
    lost: u32,
}

impl Response {
    fn record(
        &mut self,
        ordinal: u64,
        record: &ReceivedAsdu,
        ca: u16,
        cause: u8,
        context: &Context,
        limit: u32,
    ) {
        let id = record.asdu.identifier;
        if id.common_address != ca
            || id.originator != 0
            || id.transmission.test
            || id.transmission.negative
            || u8::from(id.transmission.cause) != cause
        {
            return;
        }
        let Ok(message) = Message::try_from((id, record.asdu.raw.as_ref())) else {
            self.lost = self.lost.saturating_add(1);
            return;
        };
        for object in message {
            if self.rows.len() >= limit as usize {
                self.lost = self.lost.saturating_add(1);
                continue;
            }
            let Some(credit) = context
                .budget
                .reserve(size_of::<(u64, Signal, ByteLease)>() * 2)
            else {
                self.lost = self.lost.saturating_add(1);
                continue;
            };
            self.rows
                .push_back((ordinal, Signal::from_record(record, object), credit));
        }
    }

    /// An ACTTERM only proves protocol completion. Publish after draining every
    /// monitoring ASDU admitted before the terminal, excluding earlier traffic.
    fn finish(&mut self, completion: Completion) -> DriverResult<()> {
        self.sequence = completion.transmission_ordinal;
        let receipt = Interrogation {
            ca: completion.target.common_address,
            counter: matches!(completion.target.kind, Kind::Counter),
            qualifier: completion.qualifier,
            acceptance: completion.acceptance,
            termination: completion.terminal,
            completed: matches!(completion.result, Conclusion::Completed),
        };
        if !receipt.completed {
            self.rows.clear();
            self.coverage = Coverage {
                reason: Some("interrogation_rejected".into()),
                generation: Some(self.sequence.to_string()),
                interrogation: Some(receipt),
                ..Coverage::default()
            };
            return Ok(());
        }
        let begin = completion
            .begin
            .ok_or_else(|| DriverError::ValidationError("station acceptance missing".into()))?;
        self.rows.retain(|(ordinal, _, _)| {
            *ordinal > begin.enqueued && *ordinal <= completion.end.enqueued
        });
        let lost = completion.end.dropped.saturating_sub(begin.dropped);
        self.lost = self
            .lost
            .saturating_add(u32::try_from(lost).unwrap_or(u32::MAX));
        self.coverage = Coverage {
            interrogation: Some(receipt),
            endpoint: None,
            complete: self.lost == 0,
            gaps: self.lost,
            reason: (self.lost != 0).then(|| "interrogation_incomplete".into()),
            generation: Some(self.sequence.to_string()),
            first: self.rows.front().map(|(index, _, _)| index.to_string()),
            last: Some(completion.end.enqueued.to_string()),
        };
        Ok(())
    }

    fn page(&mut self, limit: usize, context: &Context) -> DriverResult<Page> {
        self.retained.clear();
        let mut page = Page {
            coverage: self.coverage.clone(),
            stage: if self
                .coverage
                .interrogation
                .as_ref()
                .is_some_and(|r| r.completed)
            {
                "interrogation_terminated"
            } else {
                "interrogation_rejected"
            }
            .into(),
            ..Page::default()
        };
        while page.entries.len() < limit {
            let Some((_, signal, credit)) = self.rows.pop_front() else {
                break;
            };
            let reservation = context
                .budget
                .reserve(4096)
                .ok_or(DriverError::DataAdmission)?;
            self.retained.extend([reservation, credit]);
            page.entries.push(signal.entry()?);
        }
        page.more = !self.rows.is_empty();
        page.coverage.complete &= !page.more;
        Ok(page)
    }
}

impl Link {
    /// No registration in the gateway acquisition engine or the production scheduler.
    async fn open(
        target: &IsolatedTarget,
        config: ConnectionConfig,
        context: &Context,
    ) -> DriverResult<Self> {
        let socket = isolated::connect(target, context).await?;
        let (session, task) = Connection::with_stream(config, socket);
        let input = session
            .take_monitoring()
            .await
            .ok_or(DriverError::ServiceUnavailable)?;
        let stop = task.cancel_token();
        let mut link = Self {
            session,
            stop,
            io: Some(task.spawn()),
            input,
            consumed: 0,
            response: Response::default(),
        };
        let active = tokio::select! {
            biased;
            _=context.cancel.cancelled()=>false,
            _=time::sleep_until(context.deadline.into())=>false,
            ready=link.session.wait_for_state(ConnectionLifecycle::Active)=>ready,
        };
        if !active {
            link.close().await?;
            return Err(DriverError::SessionError(
                "IEC 104 data transfer was not established".into(),
            ));
        }
        Ok(link)
    }

    async fn close(&mut self) -> DriverResult<()> {
        self.stop.cancel();
        if let Some(io) = self.io.take() {
            io.await.map_err(|e| DriverError::ShutdownIncomplete {
                reason: e.to_string(),
            })?;
        }
        Ok(())
    }

    /// Keep receiving in parallel with the original read command. Never count
    /// an unsolicited update or another station as part of that interrogation.
    async fn interrogate(
        &mut self,
        ca: u16,
        qualifier: u8,
        counter: bool,
        context: &Context,
        limit: u32,
    ) -> DriverResult<()> {
        let target = Target::try_from(if counter {
            Input::Counter { ca, qualifier }
        } else {
            Input::General { ca, qualifier }
        })?;
        let cause = if !counter {
            qualifier
        } else if qualifier == 5 {
            37
        } else {
            37 + qualifier
        };
        let query = self.session.interrogate(
            Asdu::try_from(target)?,
            context.deadline,
            context.cancel.clone().into(),
        );
        tokio::pin!(query);
        self.response = Response::default();
        let final_state = loop {
            tokio::select! {
                biased;
                result=&mut query=>break result.map_err(DriverError::from)?,
                value=self.input.recv()=>{
                    // The native confirmation boundaries already count all dropped frames.
                    // Never count a queue marker as a received interrogation object.
                    let Event::Frame(record)=value.ok_or(DriverError::ServiceUnavailable)? else {continue;};
                    self.consumed+=1;
                    self.response.record(self.consumed,&record,ca,cause,context,limit);
                }
            }
        };
        while self.consumed < final_state.end.enqueued {
            context.remaining()?;
            let Event::Frame(record) = self.input.try_recv().ok_or_else(|| {
                DriverError::InvalidStateError("monitoring queue boundary unavailable".into())
            })?
            else {
                continue;
            };
            self.consumed += 1;
            self.response
                .record(self.consumed, &record, ca, cause, context, limit);
        }
        self.response.finish(final_state)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Station {
    pub(crate) fn prepare(target: IsolatedTarget) -> DriverResult<Arc<dyn Session>> {
        let config: Iec104ChannelConfig =
            serde_json::from_value(target.config.clone()).map_err(|_| {
                DriverError::ValidationError("invalid IEC 104 connection settings".into())
            })?;
        config.validate()?;
        let ip: IpAddr = config.host.parse().map_err(|_| {
            DriverError::ValidationError("a numeric station address is required".into())
        })?;
        isolated::validate(&target, Protocol::Iec104, SocketAddr::new(ip, config.port))?;
        Ok(Arc::new(Self {
            target,
            connection: ConnectionConfig::from(&config),
            state: Mutex::new(None),
        }))
    }
}

#[async_trait]
impl Session for Station {
    async fn execute(&self, command: Command, context: Context) -> DriverResult<Page> {
        let mut state = self.state.lock().await;
        match command {
            Command::Open if state.is_none() => {
                *state = Some(Link::open(&self.target, self.connection.clone(), &context).await?);
                Ok(Page {
                    stage: "data_transfer_active".into(),
                    ..Page::default()
                })
            }
            Command::Close => {
                if let Some(mut link) = state.take() {
                    link.close().await?;
                }
                Ok(Page {
                    stage: "closed".into(),
                    ..Page::default()
                })
            }
            Command::Interrogate {
                ca,
                qualifier,
                counter,
            } => {
                context.remaining()?;
                let link = state.as_mut().ok_or(DriverError::ServiceUnavailable)?;
                link.interrogate(ca, qualifier, counter, &context, self.target.limits.items)
                    .await?;
                link.response
                    .page(self.target.limits.page as usize, &context)
            }
            Command::Next => {
                let link = state.as_mut().ok_or(DriverError::ServiceUnavailable)?;
                link.response
                    .page(self.target.limits.page as usize, &context)
            }
            _ => Err(DriverError::InvalidStateError(
                "unsupported IEC 104 engineering operation".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Fact, Message, Signal};
    use bytes::Bytes;
    use ng_gateway_models::{commissioning::Acquisition, sample::QualityValidity};
    use ng_proto_iec104::asdu::Asdu;
    use serde_json::json;
    use std::error::Error;

    #[test]
    fn original_cause_siq_and_test_are_independent_of_the_boolean_value(
    ) -> Result<(), Box<dyn Error>> {
        for (cot, siq, validity, unavailable) in [
            (20, 1, QualityValidity::Good, false),
            (3, 0x81, QualityValidity::Invalid, false),
            (21, 0x21, QualityValidity::Questionable, false),
            (0x83, 1, QualityValidity::Questionable, true),
            (0x43, 1, QualityValidity::Good, true),
        ] {
            let asdu =
                Asdu::try_from(Bytes::from(vec![1, 1, cot, 7, 0x34, 0x12, 0x07, 0, 1, siq]))?;
            let id = asdu.identifier;
            let object = Message::try_from((id, asdu.raw.as_ref()))?
                .into_iter()
                .next()
                .ok_or("no single point")?;
            let sample = Signal {
                id,
                object,
                received_ms: 731,
            }
            .entry()?;
            assert_eq!(sample.native_id, "4660:65543:1");
            assert_eq!(sample.unavailable.is_some(), unavailable);
            assert_eq!(sample.readable, !unavailable);
            assert!(!sample.writable);
            let value = sample.sample.ok_or("missing observation")?;
            assert_eq!(value.value, json!(true));
            assert_eq!(
                value.acquisition,
                Acquisition::Iec104 {
                    cause: cot & 63,
                    originator: 7,
                    negative: cot & 0x40 != 0
                }
            );
            let quality = value.quality.ok_or("missing SIQ")?;
            assert_eq!(quality.validity, validity);
            assert_eq!(quality.test, Some(cot & 0x80 != 0));
            let raw = quality.raw.ok_or("no SIQ bytes")?;
            assert_eq!(&*raw.protocol, "iec104-siq");
            assert_eq!(raw.bit_len, 8);
            assert_eq!(&*raw.bytes, &[siq]);
        }
        Ok(())
    }
}
