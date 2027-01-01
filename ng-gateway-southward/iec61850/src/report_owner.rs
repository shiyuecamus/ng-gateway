//! RCB acquisition on the same bounded association reader and writer.
//!
//! Reports received during enable are retained for the later GI owner. No
//! activation response or pre-GI report can publish a Current point.

use crate::{
    association::{
        budget, error, Link, PendingWrite, RequestDeadlines, SessionPayload, WriteStep, Writer,
    },
    config::{config_error, Limits, MmsConfig, ReportSource},
    handle::MmsCatalog,
    mapping,
    report_projection::ReportProjection,
};
use binding::Issue;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use mms::{
    InformationReport, Limits as MmsLimits, ObjectName, Pdu, Request, Response, VariableAccess,
    WriteResult,
};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use ng_proto_iec61850::{
    ber::BitString,
    mms::{
        codec as mms,
        data::{AccessError, AccessResult, Data},
        owner::{ReceiveOutcome, UnconfirmedFrame, WriteCompletion},
        report::{
            self,
            activation::{Action, Activation, Phase},
            binding, rcb,
        },
    },
};
use rcb::Layout;
use report::Limits as ReportLimits;
use std::{
    borrow::Cow,
    collections::HashSet,
    mem::{self, size_of},
    time::{Duration, Instant},
};
use tokio::time as tokio_time;
use tokio_util::sync::CancellationToken;

pub(crate) struct ReportActivation {
    pub source_index: usize,
    pub source_epoch: u64,
    pub layout: Layout,
    pub activation: Activation,
    pub projection: ReportProjection,
}

impl ReportActivation {
    /// Apply the decoded response to the original per-source activation.
    fn complete_action(
        &mut self,
        action: Action,
        raw: &[u8],
        codec_limits: MmsLimits,
    ) -> DriverResult<()> {
        let pdu = mms::decode(raw, codec_limits, &mut budget()?).map_err(error)?;
        match (action, pdu) {
            (
                Action::ReadRcb,
                Pdu::Response {
                    service: Response::Read { results, .. },
                    ..
                },
            ) => {
                let [AccessResult::Success(value)] = results.as_slice() else {
                    return Err(error("RCB readback did not return one value"));
                };
                let observed = self.layout.read(value).map_err(error)?;
                self.activation.readback(&observed).map_err(error)
            }
            (
                Action::WriteResv(_)
                | Action::WriteResvTms(_)
                | Action::WriteEntryId(_)
                | Action::WriteTrgOps(_)
                | Action::WriteRptEna(_),
                Pdu::Response {
                    service: Response::Write { results },
                    ..
                },
            ) => {
                let [result] = results.as_slice() else {
                    return Err(error("RCB write result count differs from request"));
                };
                if matches!(action, Action::WriteEntryId(_))
                    && matches!(result, WriteResult::Failure(AccessError::ValueInvalid))
                {
                    return Err(error(self.activation.entry_unavailable()));
                }
                self.activation
                    .write_result(matches!(result, WriteResult::Success))
                    .map_err(error)
            }
            (
                Action::WriteResv(_)
                | Action::WriteResvTms(_)
                | Action::WriteEntryId(_)
                | Action::WriteTrgOps(_)
                | Action::WriteRptEna(_),
                Pdu::ConfirmedError { .. } | Pdu::Reject(_),
            ) => self.activation.write_result(false).map_err(error),
            (_, other) => Err(error(format!(
                "unexpected RCB activation response: {other:?}"
            ))),
        }
    }
}

#[derive(Default)]
pub(crate) struct EarlyReports {
    pub frames: Vec<EarlyReport>,
    pub requires_resync: HashSet<usize>,
    retained_bytes: usize,
}

pub(crate) struct EarlyReport {
    pub source_index: usize,
    pub raw: Bytes,
    pub received: DateTime<Utc>,
}

impl EarlyReports {
    pub(crate) fn take_source(
        &mut self,
        source_index: usize,
    ) -> DriverResult<(Vec<EarlyReport>, bool)> {
        let mut selected = Vec::new();
        let mut others = Vec::new();
        selected
            .try_reserve(self.frames.len())
            .map_err(|cause| error(format!("early report transfer allocation failed: {cause}")))?;
        others
            .try_reserve(self.frames.len())
            .map_err(|cause| error(format!("early report transfer allocation failed: {cause}")))?;
        for frame in mem::take(&mut self.frames) {
            if frame.source_index == source_index {
                selected.push(frame);
            } else {
                others.push(frame);
            }
        }
        self.retained_bytes = others
            .iter()
            .try_fold(0usize, |bytes, frame| {
                bytes.checked_add(frame.raw.len().checked_add(size_of::<EarlyReport>())?)
            })
            .ok_or_else(|| error("early report retained byte charge overflow"))?;
        self.frames = others;
        Ok((selected, self.requires_resync.remove(&source_index)))
    }
}

pub(crate) fn write_attribute(
    link: &mut Link,
    source: &ReportSource,
    attribute: &str,
    value: Data<'_>,
    deadline: Instant,
) -> DriverResult<PendingWrite> {
    link.prepare_request(
        &Request::Write {
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed(&source.rcb.domain),
                    item: Cow::Owned(format!("{}${attribute}", source.rcb.item)),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
            values: vec![value],
        },
        RequestDeadlines {
            send: deadline,
            response: deadline,
        },
    )
}

fn prepare_action(
    link: &mut Link,
    source: &ReportSource,
    action: Action,
    deadline: Instant,
) -> DriverResult<PendingWrite> {
    match action {
        Action::WriteResv(value) => {
            write_attribute(link, source, "Resv", Data::Boolean(value), deadline)
        }
        Action::WriteResvTms(value) => write_attribute(
            link,
            source,
            "ResvTms",
            Data::Integer(i128::from(value)),
            deadline,
        ),
        Action::WriteEntryId(value) => write_attribute(
            link,
            source,
            "EntryID",
            Data::OctetString(Cow::Borrowed(&value)),
            deadline,
        ),
        Action::WriteTrgOps(triggers) => {
            let bits = u8::from(triggers.data_change) << 6
                | u8::from(triggers.quality_change) << 5
                | u8::from(triggers.data_update) << 4
                | u8::from(triggers.integrity) << 3
                | u8::from(triggers.general_interrogation) << 2;
            let encoded = [bits];
            let value = Data::BitString(BitString::new(2, &encoded).map_err(error)?.into());
            write_attribute(link, source, "TrgOps", value, deadline)
        }
        Action::WriteRptEna(value) => {
            write_attribute(link, source, "RptEna", Data::Boolean(value), deadline)
        }
        Action::ReadRcb => link.prepare_request(
            &Request::Read {
                specification_with_result: false,
                access: VariableAccess::Explicit(
                    vec![ObjectName::Domain {
                        domain: Cow::Borrowed(&source.rcb.domain),
                        item: Cow::Borrowed(&source.rcb.item),
                    }]
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                ),
            },
            RequestDeadlines {
                send: deadline,
                response: deadline,
            },
        ),
    }
}

pub(crate) fn route_report(
    frame: UnconfirmedFrame<'_>,
    received: DateTime<Utc>,
    enable_source: Option<usize>,
    setups: &[ReportActivation],
    catalog: &MmsCatalog,
    limits: &Limits,
    buffered: &mut EarlyReports,
) -> DriverResult<()> {
    let index = source_index(frame.report(), catalog)?;
    let phase = setups[index].activation.phase();
    let permitted = matches!(
        phase,
        Phase::NeedEnabledReadback | Phase::AwaitEnabledReadback | Phase::EnabledWithoutBaseline
    ) || enable_source == Some(index) && phase == Phase::AwaitEnable;
    if !permitted {
        return Err(error("MMS report arrived before this RCB enable was sent"));
    }
    let binding = &catalog.reports[index].binding;
    let raw = frame.raw();
    let report = report::decode(
        frame.into_report(),
        binding.member_count(),
        ReportLimits {
            max_members: limits.max_dataset_members,
            max_binding_bytes: limits.max_schema_bytes,
        },
    )
    .map_err(error)?;
    match binding.validate(&report) {
        Ok(()) => {}
        Err(Issue::BufferOverflow) => {
            buffered.requires_resync.insert(index);
        }
        Err(cause) => return Err(error(format!("MMS report binding changed: {cause}"))),
    }
    if let Some(time) = report.time_of_entry {
        mapping::report_time_of_entry(time)?;
    }
    setups[index].projection.validate_payload(&report)?;
    let charge = raw
        .len()
        .checked_add(size_of::<EarlyReport>())
        .ok_or_else(|| error("early report byte charge overflow"))?;
    buffered.retained_bytes = buffered
        .retained_bytes
        .checked_add(charge)
        .filter(|total| *total <= limits.max_interleaved_bytes)
        .ok_or_else(|| error("early report byte budget exhausted"))?;
    if buffered.frames.len() >= limits.max_interleaved_events {
        return Err(error("early report event budget exhausted"));
    }
    buffered
        .frames
        .try_reserve(1)
        .map_err(|cause| error(format!("early report allocation failed: {cause}")))?;
    buffered.frames.push(EarlyReport {
        source_index: index,
        raw: Bytes::copy_from_slice(raw),
        received,
    });
    Ok(())
}

pub(crate) fn source_index(
    information: &InformationReport<'_>,
    catalog: &MmsCatalog,
) -> DriverResult<usize> {
    let Some(AccessResult::Success(Data::VisibleString(id))) = information.results.first() else {
        return Err(error("MMS report has no visible RptID"));
    };
    catalog
        .reports
        .iter()
        .position(|engineering| engineering.binding.report_id() == id)
        .ok_or_else(|| error("MMS report RptID is not engineered"))
}

enum ExchangeEvent {
    Received(DriverResult<SessionPayload>),
    Written(DriverResult<WriteStep>),
}

/// Use each exact engineered RCB without losing a report that races its enable response.
pub(crate) async fn activate(
    link: &mut Link,
    writer: &mut Writer,
    setups: &mut [ReportActivation],
    catalog: &MmsCatalog,
    channel: &MmsConfig,
    source_timeout: Duration,
    cancel: &CancellationToken,
) -> DriverResult<EarlyReports> {
    let limits = &channel.limits;
    if setups.len() != catalog.reports.len()
        || setups
            .iter()
            .zip(&catalog.reports)
            .any(|(setup, engineering)| setup.source_index != engineering.source_index)
    {
        return Err(config_error(
            "RCB activation sources differ from the verified catalog",
        ));
    }
    let mut buffered = EarlyReports::default();
    let mut late_events = 0usize;
    let mut late_bytes = 0usize;
    for source_index in 0..setups.len() {
        let deadline = Instant::now()
            .checked_add(source_timeout)
            .ok_or_else(|| config_error("RCB activation deadline overflow"))?;
        loop {
            if setups[source_index].activation.phase() == Phase::EnabledWithoutBaseline {
                break;
            }
            let Some(action) = setups[source_index]
                .activation
                .next_action()
                .map_err(error)?
            else {
                return Err(error("RCB activation has no action in a waiting phase"));
            };
            let source = channel
                .report_sources
                .get(setups[source_index].source_index)
                .ok_or_else(|| error("RCB source index changed"))?;
            let mut pending = prepare_action(link, source, action, deadline)?;
            let ticket = pending.ticket;
            let mut written = false;
            let mut response = None::<Bytes>;
            loop {
                if written && response.is_some() {
                    break;
                }
                let event = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                    _ = tokio_time::sleep_until(deadline.into()) => return Err(error("RCB activation deadline elapsed")),
                    received = link.receive_payload() => ExchangeEvent::Received(received),
                    progress = writer.advance(&mut pending), if !written => ExchangeEvent::Written(progress),
                };
                if Instant::now() >= deadline {
                    return Err(error(
                        "RCB activation completed an event after its deadline",
                    ));
                }
                match event {
                    ExchangeEvent::Received(received) => {
                        let mut payload = received?;
                        let received_at = Utc::now();
                        let (raw, outcome) = link.classify(&mut payload)?;
                        match outcome {
                            ReceiveOutcome::Matched { ticket: actual, .. } if actual == ticket => {
                                if response.is_some() || !pending.started() {
                                    return Err(error("RCB response arrived before request bytes or more than once"));
                                }
                                late_events = 0;
                                late_bytes = 0;
                                response = Some(raw);
                            }
                            ReceiveOutcome::Unconfirmed(frame) => {
                                route_report(
                                    frame,
                                    received_at,
                                    (matches!(action, Action::WriteRptEna(true))
                                        && pending.started())
                                    .then_some(source_index),
                                    setups,
                                    catalog,
                                    limits,
                                    &mut buffered,
                                )?;
                            }
                            ReceiveOutcome::Late { .. } => {
                                late_events = late_events.saturating_add(1);
                                late_bytes = late_bytes.saturating_add(raw.len());
                                if late_events > limits.max_interleaved_events
                                    || late_bytes > limits.max_interleaved_bytes
                                {
                                    return Err(error(
                                        "RCB activation late-response budget exhausted",
                                    ));
                                }
                            }
                            other => {
                                return Err(error(format!(
                                    "unowned RCB activation event: {other:?}"
                                )))
                            }
                        }
                    }
                    ExchangeEvent::Written(progress) => match progress? {
                        WriteStep::More => {}
                        WriteStep::Complete(actual) => {
                            if actual != ticket {
                                return Err(error("RCB writer completed another ticket"));
                            }
                            let completion = link.written(ticket)?;
                            if !(completion == WriteCompletion::AwaitingResponse
                                && response.is_none()
                                || completion == WriteCompletion::IgnoredRetired
                                    && response.is_some())
                            {
                                return Err(error("RCB writer and response evidence disagree"));
                            }
                            written = true;
                        }
                    },
                }
            }
            let raw = response.ok_or_else(|| error("RCB activation lost its response"))?;
            setups[source_index].complete_action(action, &raw, link.codec_limits())?;
            if Instant::now() >= deadline {
                return Err(error("RCB activation response exceeded its deadline"));
            }
        }
    }
    Ok(buffered)
}
