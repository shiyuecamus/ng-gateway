//! GI request evidence remains below Current until the host accepts its baseline.
//! One association owner drives the write, report receive, segment assembly and
//! response correlation without an independent reader task.

use crate::{
    association::{budget, error, Link, SessionPayload, WriteStep, Writer},
    config::{config_error, MmsConfig},
    handle::MmsCatalog,
    mapping,
    report_owner::{self, EarlyReports, ReportActivation},
    report_projection::{ReportProjection, StagedFields},
    report_stream::{ActiveSource, Context},
};
use baseline::{Gate, State};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use mms::{Limits as MmsLimits, Pdu, Response, WriteResult};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, SampleIngress},
};
use ng_proto_iec61850::mms::{
    codec as mms,
    data::Data,
    owner::{ReceiveOutcome, Ticket, UnconfirmedFrame, WriteCompletion},
    report::{
        self,
        activation::Phase,
        baseline::{self, Observation},
        order, segments,
    },
};
use order::{Guard, Limits as OrderLimits, Outcome};
use report::{Limits, Report};
use segments::{Assembler, Limits as SegmentsLimits, Outcome as SegmentsOutcome};
use std::{
    future,
    mem::size_of,
    ops::Range,
    slice,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time as tokio_time;
use tokio_util::sync::CancellationToken;

pub(crate) struct GiEvidence {
    pub source_index: usize,
    pub source_epoch: u64,
    pub gate: Gate,
    pub started: Instant,
    pub deadline: Instant,
    pub association: u64,
    pub assembler: Assembler,
    pub order: Guard,
    pub history: Vec<Bytes>,
    pub candidate: Range<usize>,
    pub resynchronized: bool,
    pub staged: StagedFields,
}

impl GiEvidence {
    /// Complete the GI-to-host boundary at the host's monotonic admission point.
    /// The caller still owns the association and must close it on any error.
    pub(crate) fn admit_baseline(
        self,
        setup: &ReportActivation,
        catalog: &MmsCatalog,
        ingress: &dyn SampleIngress,
        generation: IngressGeneration,
    ) -> DriverResult<ActiveSource> {
        if self.source_index != setup.source_index || self.source_epoch != setup.source_epoch {
            return Err(config_error("GI evidence belongs to another report source"));
        }
        let GiEvidence {
            source_index,
            source_epoch,
            mut gate,
            started,
            deadline,
            association,
            assembler,
            order,
            history: _,
            candidate: _,
            resynchronized: _,
            staged,
        } = self;
        let scratch = StagedFields::new(&setup.projection)?;
        let baseline = setup
            .projection
            .baseline(staged, catalog, generation, source_epoch)?;
        let sample_count = setup.projection.point_count();
        let accepted = ingress
            .accept_before(generation, baseline.data(), deadline)
            .map_err(|cause| error(format!("GI host admission rejected: {cause}")))?;
        if accepted.receipt.accepted_samples != sample_count {
            return Err(error(
                "GI host receipt differs from complete projected baseline",
            ));
        }
        let elapsed = accepted
            .admitted_no_later_than
            .checked_duration_since(started)
            .ok_or_else(|| error("GI host admission preceded request start"))?;
        let elapsed_ms = u64::try_from(elapsed.as_millis())
            .map_err(|_| error("GI host admission duration overflow"))?;
        gate.host_accepted(true, elapsed_ms).map_err(error)?;
        if let Some(entry) = assembler.baseline_entry() {
            catalog.reports[source_index].record_entry(generation, Some(entry))?;
        }
        Ok(ActiveSource {
            source_index,
            source_epoch,
            association,
            started,
            assembler,
            order,
            scratch,
        })
    }
}

struct GiStage {
    association: u64,
    source_epoch: u64,
    order: Guard,
    gate: Gate,
    history: Vec<Bytes>,
    history_bytes: usize,
    candidate: Option<Range<usize>>,
    staged: StagedFields,
    max_frames: usize,
    max_bytes: usize,
}

impl GiStage {
    fn commit(
        &mut self,
        reports: &[Report<'_>],
        frames: Vec<Bytes>,
        now_ms: u64,
        received: DateTime<Utc>,
        projection: &ReportProjection,
        catalog: &MmsCatalog,
    ) -> DriverResult<()> {
        let Outcome::Plan(plan) = self.order.plan(reports) else {
            return Err(error("GI report ordering requires resynchronization"));
        };
        let observation = self
            .gate
            .observe(self.association, self.source_epoch, &plan, now_ms)
            .map_err(error)?;
        let count = self
            .history
            .len()
            .checked_add(frames.len())
            .ok_or_else(|| error("GI frame count overflow"))?;
        let added = frames
            .iter()
            .try_fold(0usize, |bytes, frame| {
                bytes.checked_add(frame.len().checked_add(size_of::<Bytes>())?)
            })
            .ok_or_else(|| error("GI frame byte charge overflow"))?;
        let total = self
            .history_bytes
            .checked_add(added)
            .ok_or_else(|| error("GI retained bytes overflow"))?;
        if count > self.max_frames || total > self.max_bytes {
            return Err(error("GI retained report budget exhausted"));
        }
        self.history
            .try_reserve(frames.len())
            .map_err(|cause| error(format!("GI history allocation failed: {cause}")))?;
        projection.stage(
            reports,
            plan.decisions(),
            received,
            &mut self.staged,
            catalog,
        )?;
        let start = self.history.len();
        self.history.extend(frames);
        self.history_bytes = total;
        if observation == Observation::GiCandidate {
            self.candidate = Some(start..self.history.len());
        }
        plan.commit();
        Ok(())
    }
}

struct GiRuntime<'a> {
    assembler: Assembler,
    stage: GiStage,
    projection: &'a ReportProjection,
    catalog: &'a MmsCatalog,
    report_limits: Limits,
    codec_limits: MmsLimits,
}

impl GiRuntime<'_> {
    fn send_started(&mut self, ticket: Ticket, now_ms: u64) -> DriverResult<()> {
        self.stage
            .gate
            .send_started(ticket, now_ms)
            .map_err(error)?;
        self.assembler.begin_continuity().map_err(error)
    }

    fn check_report_shapes(
        projection: &ReportProjection,
        reports: &[Report<'_>],
    ) -> DriverResult<()> {
        for report in reports {
            projection.validate_payload(report)?;
            if let Some(time) = report.time_of_entry {
                mapping::report_time_of_entry(time)?;
            }
        }
        Ok(())
    }

    fn ingest(
        &mut self,
        raw: &Bytes,
        frame: UnconfirmedFrame<'_>,
        now_ms: u64,
        received: DateTime<Utc>,
    ) -> DriverResult<()> {
        let outcome = self
            .assembler
            .ingest(self.stage.association, frame, now_ms)
            .map_err(error)?;
        match outcome {
            SegmentsOutcome::Pending => Ok(()),
            SegmentsOutcome::Single(report) => {
                Self::check_report_shapes(self.projection, slice::from_ref(&report))?;
                self.stage.commit(
                    &[report],
                    vec![raw.clone()],
                    now_ms,
                    received,
                    self.projection,
                    self.catalog,
                )
            }
            SegmentsOutcome::Segments(completed) => {
                let mut frames = Vec::new();
                frames
                    .try_reserve_exact(completed.len())
                    .map_err(|cause| error(format!("GI segment allocation failed: {cause}")))?;
                for index in 0..completed.len() {
                    let value = completed
                        .frame(index)
                        .ok_or_else(|| error("GI completed segment missing"))?;
                    frames.push(Bytes::copy_from_slice(value));
                }
                let mut reports = Vec::new();
                reports
                    .try_reserve_exact(frames.len())
                    .map_err(|cause| error(format!("GI report allocation failed: {cause}")))?;
                for value in &frames {
                    let frame = UnconfirmedFrame::decode(value, self.codec_limits, &mut budget()?)
                        .map_err(error)?;
                    reports.push(
                        report::decode(
                            frame.into_report(),
                            self.projection.member_count(),
                            self.report_limits,
                        )
                        .map_err(error)?,
                    );
                }
                Self::check_report_shapes(self.projection, &reports)?;
                self.stage.commit(
                    &reports,
                    frames.clone(),
                    now_ms,
                    received,
                    self.projection,
                    self.catalog,
                )
            }
            SegmentsOutcome::ResyncRequired(cause) => Err(error(format!(
                "GI segment assembly requires resynchronization: {cause:?}"
            ))),
        }
    }

    fn expire(&mut self, now_ms: u64) -> DriverResult<()> {
        if let Some(cause) = self.assembler.expire(now_ms).map_err(error)? {
            return Err(error(format!("GI segment assembly expired: {cause:?}")));
        }
        self.stage.gate.expire(now_ms).map_err(error)
    }
}

fn elapsed_ms(start: Instant) -> DriverResult<u64> {
    u64::try_from(start.elapsed().as_millis()).map_err(|_| error("GI monotonic duration overflow"))
}

async fn wait_for_segment(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio_time::sleep_until(deadline.into()).await,
        None => future::pending().await,
    }
}

enum GiEvent {
    Received(DriverResult<SessionPayload>),
    Written(DriverResult<WriteStep>),
    SegmentDeadline,
}

pub(crate) struct GiOwner<'a> {
    pub link: &'a mut Link,
    pub writer: &'a mut Writer,
    pub setups: &'a [ReportActivation],
    pub catalog: &'a MmsCatalog,
    pub channel: &'a MmsConfig,
    pub early: &'a mut EarlyReports,
    pub active: &'a mut [ActiveSource],
    pub ingress: &'a dyn SampleIngress,
    pub generation: IngressGeneration,
    pub cancel: &'a CancellationToken,
}

impl GiOwner<'_> {
    pub(crate) async fn request(&mut self, source_index: usize) -> DriverResult<GiEvidence> {
        let setup = self
            .setups
            .get(source_index)
            .ok_or_else(|| config_error("GI source index is invalid"))?;
        if setup.activation.phase() != Phase::EnabledWithoutBaseline || setup.source_epoch == 0 {
            return Err(config_error(
                "GI source lacks an enabled, versioned RCB owner",
            ));
        }
        let engineering = self
            .catalog
            .reports
            .get(source_index)
            .ok_or_else(|| config_error("GI catalog source is absent"))?;
        let source = self
            .channel
            .report_sources
            .get(setup.source_index)
            .ok_or_else(|| config_error("GI configured RCB is absent"))?;
        let timeout = Duration::from_millis(self.channel.limits.report_gi_timeout_ms);
        let start = Instant::now();
        let deadline = start
            .checked_add(timeout)
            .ok_or_else(|| config_error("GI deadline overflow"))?;
        let mut pending =
            report_owner::write_attribute(self.link, source, "GI", Data::Boolean(true), deadline)?;
        let ticket: Ticket = pending.ticket;
        let deadline_ms = u64::try_from(timeout.as_millis())
            .map_err(|_| config_error("GI deadline millisecond overflow"))?;
        let gate = Gate::new(ticket, setup.source_epoch, deadline_ms, 0).map_err(error)?;
        let binding = Arc::clone(&engineering.binding);
        let limits = &self.channel.limits;
        let report_limits = Limits {
            max_members: limits.max_dataset_members,
            max_binding_bytes: limits.max_schema_bytes,
        };
        let assembler = Assembler::new(
            ticket.association,
            Arc::clone(&binding),
            report_limits,
            SegmentsLimits {
                max_pending_reports: limits.max_pending_reports,
                max_segments_per_report: limits.max_segments_per_report,
                max_pending_bytes: limits.max_interleaved_bytes,
                segment_timeout_ms: limits.report_segment_timeout_ms,
            },
            0,
        )
        .map_err(error)?;
        let order = Guard::new(
            binding,
            OrderLimits {
                max_reports_per_event: limits.max_segments_per_report,
                max_work_bytes: limits.max_batch_bytes,
            },
        )
        .map_err(error)?;
        let mut runtime = GiRuntime {
            assembler,
            stage: GiStage {
                association: ticket.association,
                source_epoch: setup.source_epoch,
                order,
                gate,
                history: Vec::new(),
                history_bytes: 0,
                candidate: None,
                staged: StagedFields::new(&setup.projection)?,
                max_frames: limits.max_interleaved_events,
                max_bytes: limits.max_interleaved_bytes,
            },
            projection: &setup.projection,
            catalog: self.catalog,
            report_limits,
            codec_limits: self.link.codec_limits(),
        };
        let (earlier, resynchronized) = self.early.take_source(source_index)?;
        if !resynchronized {
            for early in &earlier {
                let frame =
                    UnconfirmedFrame::decode(&early.raw, runtime.codec_limits, &mut budget()?)
                        .map_err(error)?;
                runtime.ingest(&early.raw, frame, 0, early.received)?;
            }
        }
        let mut written = false;
        let mut sent = false;
        let mut response = None::<Bytes>;
        let mut acknowledged = false;
        loop {
            runtime.expire(elapsed_ms(start)?)?;
            let now = Instant::now();
            for source in self.active.iter_mut() {
                source.expire(now)?;
            }
            if runtime.stage.gate.state() == State::ReadyForHost
                && runtime.assembler.pending_count() == 0
            {
                let assembler = runtime.assembler;
                let stage = runtime.stage;
                return Ok(GiEvidence {
                    source_index,
                    source_epoch: stage.source_epoch,
                    gate: stage.gate,
                    started: start,
                    deadline,
                    association: stage.association,
                    assembler,
                    order: stage.order,
                    history: stage.history,
                    candidate: stage
                        .candidate
                        .ok_or_else(|| error("GI candidate disappeared"))?,
                    resynchronized,
                    staged: stage.staged,
                });
            }
            if written && !acknowledged {
                if let Some(raw) = response.take() {
                    let pdu =
                        mms::decode(&raw, runtime.codec_limits, &mut budget()?).map_err(error)?;
                    let accepted = matches!(pdu, Pdu::Response { service: Response::Write { results }, .. } if results == [WriteResult::Success]);
                    runtime
                        .stage
                        .gate
                        .write_result(ticket, accepted, elapsed_ms(start)?)
                        .map_err(error)?;
                    acknowledged = true;
                    continue;
                }
            }
            let mut segment_due = runtime
                .assembler
                .next_deadline_ms()
                .and_then(|ms| start.checked_add(Duration::from_millis(ms)));
            for source in self.active.iter() {
                if let Some(deadline) = source.next_deadline()? {
                    segment_due =
                        Some(segment_due.map_or(deadline, |current| current.min(deadline)));
                }
            }
            // Do not let the last segment of a historical GI serve as this
            // request's evidence. Existing segment and request deadlines still apply.
            let may_write =
                !written && (pending.started() || runtime.assembler.pending_count() == 0);
            let event = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                _ = tokio_time::sleep_until(deadline.into()) => return Err(error("GI request deadline elapsed")),
                _ = wait_for_segment(segment_due) => GiEvent::SegmentDeadline,
                received = self.link.receive_payload() => GiEvent::Received(received),
                progress = self.writer.advance(&mut pending), if may_write => GiEvent::Written(progress),
            };
            let now_ms = elapsed_ms(start)?;
            runtime.expire(now_ms)?;
            match event {
                GiEvent::SegmentDeadline => continue,
                GiEvent::Received(received) => {
                    let mut payload = received?;
                    let received_at = Instant::now();
                    let received = Utc::now();
                    if pending.started() && !sent {
                        runtime.send_started(ticket, now_ms)?;
                        sent = true;
                    }
                    let (raw, outcome) = self.link.classify(&mut payload)?;
                    match outcome {
                        ReceiveOutcome::Matched { ticket: actual, .. } if actual == ticket => {
                            if response.is_some() || !pending.started() {
                                return Err(error(
                                    "GI response arrived before request bytes or more than once",
                                ));
                            }
                            response = Some(raw);
                        }
                        ReceiveOutcome::Unconfirmed(frame) => {
                            let actual = report_owner::source_index(frame.report(), self.catalog)?;
                            if actual == source_index {
                                runtime.ingest(&raw, frame, now_ms, received)?;
                            } else if let Some(active) = self.active.get_mut(actual) {
                                let context = Context {
                                    setups: self.setups,
                                    catalog: self.catalog,
                                    ingress: self.ingress,
                                    generation: self.generation,
                                    limits,
                                    codec_limits: self.link.codec_limits(),
                                };
                                active.ingest(frame, received_at, received, &context)?;
                            } else {
                                report_owner::route_report(
                                    frame,
                                    received,
                                    None,
                                    self.setups,
                                    self.catalog,
                                    limits,
                                    self.early,
                                )?;
                            }
                        }
                        ReceiveOutcome::Late { .. } => {
                            return Err(error("GI association received an unowned late response"))
                        }
                        other => {
                            return Err(error(format!(
                                "GI association received an unowned event: {other:?}"
                            )))
                        }
                    }
                }
                GiEvent::Written(progress) => {
                    let progress = progress?;
                    if pending.started() && !sent {
                        runtime.send_started(ticket, now_ms)?;
                        sent = true;
                    }
                    if let WriteStep::Complete(actual) = progress {
                        if actual != ticket {
                            return Err(error("GI writer completed another ticket"));
                        }
                        let completion = self.link.written(ticket)?;
                        if !(completion == WriteCompletion::AwaitingResponse && response.is_none()
                            || completion == WriteCompletion::IgnoredRetired && response.is_some())
                        {
                            return Err(error("GI writer and response evidence disagree"));
                        }
                        written = true;
                    }
                }
            }
        }
    }
}
