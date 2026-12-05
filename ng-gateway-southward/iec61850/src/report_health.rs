//! Bounded RCB readback on the same association that owns the report stream.
//! A successful transport read is not accepted as proof unless the exact RCB
//! remains enabled, reserved and bound to the verified data set.

use crate::{
    association::{budget, error, Link, RequestDeadlines, WriteStep, Writer},
    co_owner::{self, CoWork},
    config::config_error,
    model::MmsChannel,
    report_stream::{self, ActiveSource, Context},
};
use bytes::Bytes;
use chrono::Utc;
use mms::{ObjectName, Pdu, Request, Response, VariableAccess};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use ng_proto_iec61850::{
    asn1::DecodeBudget,
    mms::{
        codec as mms,
        data::AccessResult,
        owner::{ReceiveOutcome, Ticket, WriteCompletion},
        report::activation::Issue,
    },
};
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};
use tokio::time;
use tokio_util::sync::CancellationToken;

enum Event {
    Received(DriverResult<(Bytes, DecodeBudget)>),
    Written(DriverResult<WriteStep>),
    SegmentDeadline,
    CoDeadline,
    CoProgress(usize, DriverResult<()>),
}

/// Borrowed single-owner probe state; no reader task or second association.
pub(crate) struct Owner<'a, 'context> {
    pub link: &'a mut Link,
    pub writer: &'a mut Writer,
    pub sources: &'a mut [ActiveSource],
    pub context: &'a Context<'context>,
    pub channel: &'a MmsChannel,
    pub co: &'a mut Vec<CoWork>,
    pub cancel: &'a CancellationToken,
}

/// Preserve a calling slot for any control phase that may need another send.
/// A terminal Cancel response can coexist with RCB Read in a wider window.
pub(crate) fn can_scan(link: &Link, co: &[CoWork]) -> DriverResult<bool> {
    let window = usize::from(link.calling_window()?);
    let outstanding = link.outstanding_count()?;
    if outstanding != co.iter().filter(|work| work.ticket.is_some()).count() {
        return Err(error("RCB health scan found an unowned MMS request"));
    }
    Ok(outstanding < window
        && co.iter().all(|work| {
            work.allows_health_scan() || (window > 1 && work.terminal_cancel_in_flight())
        }))
}

impl Owner<'_, '_> {
    fn expire_co(&mut self) -> DriverResult<()> {
        let mut index = 0;
        while index < self.co.len() {
            if !self.co[index].expired() {
                index += 1;
                continue;
            }
            if self.co[index].late_evidence_expired() {
                let cancel_waiting = self.co[index].late_cancel_waiting();
                self.co.remove(index);
                if cancel_waiting {
                    return Err(error(
                        "IEC Cancel evidence window ended during RCB health read",
                    ));
                }
                continue;
            }
            if self.co[index].expire() {
                index += 1;
                continue;
            }
            let outstanding = self.co[index].ticket.is_some();
            self.co.remove(index);
            if outstanding {
                return Err(error("IEC CO deadline closed its RCB health association"));
            }
        }
        Ok(())
    }

    pub(crate) async fn scan(&mut self) -> DriverResult<()> {
        if self.sources.len() != self.channel.config.report_sources.len() {
            return Err(config_error("report health source count changed"));
        }
        if !can_scan(self.link, self.co)? {
            return Err(error("RCB health scan has no safe MMS calling slot"));
        }
        let budget =
            Duration::from_millis(self.channel.config.limits.report_health_scan_timeout_ms);
        let deadline = Instant::now()
            .checked_add(budget)
            .ok_or_else(|| config_error("RCB health scan deadline overflow"))?;
        for index in 0..self.sources.len() {
            self.expire_co()?;
            self.probe(index, deadline).await?;
        }
        Ok(())
    }

    async fn probe(&mut self, index: usize, scan_deadline: Instant) -> DriverResult<()> {
        let read_budget = Duration::from_millis(self.channel.connection_policy.read_timeout_ms);
        let deadline = Instant::now()
            .checked_add(read_budget)
            .ok_or_else(|| config_error("RCB Read deadline overflow"))?
            .min(scan_deadline);
        if Instant::now() >= deadline {
            return Err(error("RCB health scan deadline elapsed"));
        }
        let source = self
            .channel
            .config
            .report_sources
            .get(index)
            .ok_or_else(|| config_error("RCB health source disappeared"))?;
        let request = Request::Read {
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
        };
        let mut pending = self.link.prepare_request(
            &request,
            RequestDeadlines {
                send: deadline,
                response: deadline,
            },
        )?;
        let ticket: Ticket = pending.ticket;
        let mut written = false;
        let mut response = None::<Bytes>;
        let mut interleaved_events = 0usize;
        let mut interleaved_bytes = 0usize;
        loop {
            self.expire_co()?;
            if Instant::now() >= deadline {
                return Err(error("RCB health Read deadline elapsed"));
            }
            if written {
                if let Some(raw) = response.take() {
                    self.validate(index, &raw)?;
                    if Instant::now() >= deadline {
                        return Err(error("RCB health Read validation exceeded its deadline"));
                    }
                    return Ok(());
                }
            }
            let segment_due = report_stream::next_segment_deadline(self.sources, Instant::now())?;
            let co_deadline = self.co.iter().map(CoWork::deadline).min();
            let event = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                _ = time::sleep_until(deadline.into()) => return Err(error("RCB health Read deadline elapsed")),
                _ = report_stream::wait_for_deadline(segment_due) => Event::SegmentDeadline,
                _ = report_stream::wait_for_deadline(co_deadline) => Event::CoDeadline,
                progress = co_owner::next_progress(self.co) => Event::CoProgress(progress.0, progress.1),
                received = self.link.receive_mms() => Event::Received(received),
                progress = self.writer.advance(&mut pending), if !written => Event::Written(progress),
            };
            if Instant::now() >= deadline {
                return Err(error("RCB health Read completed after its deadline"));
            }
            match event {
                Event::SegmentDeadline => continue,
                Event::CoDeadline => {
                    self.expire_co()?;
                }
                Event::CoProgress(index, result) => {
                    let completed = self
                        .co
                        .get_mut(index)
                        .ok_or_else(|| error("IEC CO progress lost its RCB health owner"))?
                        .progress_completed(result)?;
                    if let Some(outcome) = completed {
                        self.co.remove(index).respond(Ok(outcome));
                    } else {
                        let work = self.co.remove(index);
                        self.co.push(work);
                    }
                }
                Event::Received(received) => {
                    let (raw, mut decode) = received?;
                    let observed_at = Instant::now();
                    let received_at = Utc::now();
                    match self.link.classify(&raw, &mut decode)? {
                        ReceiveOutcome::Matched {
                            ticket: actual,
                            pdu,
                        } => {
                            if actual == ticket {
                                if response.is_some() || !pending.started() {
                                    return Err(error(
                                        "RCB health response lacks its request bytes or repeats",
                                    ));
                                }
                                response = Some(raw);
                            } else if !co_owner::resolve_response(self.co, actual, &pdu)? {
                                return Err(error(
                                    "RCB health read received an unowned CO response",
                                ));
                            }
                        }
                        ReceiveOutcome::Unconfirmed(frame) => {
                            interleaved_events = interleaved_events.saturating_add(1);
                            interleaved_bytes = interleaved_bytes.saturating_add(raw.len());
                            if interleaved_events > self.context.limits.max_interleaved_events
                                || interleaved_bytes > self.context.limits.max_interleaved_bytes
                            {
                                return Err(error(
                                    "RCB health interleaved report budget exhausted",
                                ));
                            }
                            report_stream::route_unconfirmed(
                                self.sources,
                                self.context,
                                frame,
                                observed_at,
                                received_at,
                                self.co,
                            )?;
                        }
                        other => {
                            return Err(error(format!("unowned RCB health MMS event: {other:?}")))
                        }
                    }
                }
                Event::Written(progress) => {
                    if let WriteStep::Complete(actual) = progress? {
                        if actual != ticket {
                            return Err(error("RCB health writer completed another ticket"));
                        }
                        let completion = self.link.written(ticket)?;
                        if !(completion == WriteCompletion::AwaitingResponse && response.is_none()
                            || completion == WriteCompletion::IgnoredRetired && response.is_some())
                        {
                            return Err(error("RCB health response and writer evidence disagree"));
                        }
                        written = true;
                    }
                }
            }
        }
    }

    fn validate(&self, index: usize, raw: &[u8]) -> DriverResult<()> {
        let pdu = mms::decode(raw, self.context.codec_limits, &mut budget()?).map_err(error)?;
        let Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } = pdu
        else {
            return Err(error(
                "RCB health Read received another MMS service outcome",
            ));
        };
        let [AccessResult::Success(value)] = results.as_slice() else {
            return Err(error("RCB health Read lacks one successful RCB value"));
        };
        let setup = self
            .context
            .setups
            .get(index)
            .ok_or_else(|| config_error("RCB health setup disappeared"))?;
        let observed = setup
            .layout
            .read(value)
            .map_err(|cause| config_error(format!("RCB online value shape changed: {cause}")))?;
        match setup.activation.live_readback(&observed) {
            Ok(()) => Ok(()),
            Err(Issue::Identity | Issue::UnsupportedOptions) => Err(config_error(format!(
                "RCB identity or required options changed for source {index}"
            ))),
            Err(cause) => Err(error(format!(
                "RCB source {index} lost its enabled use: {cause}"
            ))),
        }
    }
}
