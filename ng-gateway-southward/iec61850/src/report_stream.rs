//! The association owner applies complete reports to the host's sole latest-state store.
//! A source exists here only after its requested GI passed host admission.

use crate::{
    association::{budget, error, Link, WriteStep, Writer},
    co_owner::{self, prepare_job as prepare_co_job, CoWork},
    config::{config_error, Limits},
    handle::{ControlJob, MmsCatalog},
    model::{ControlPoint, MmsChannel},
    query_owner, report_health,
    report_owner::{self, ReportActivation},
    report_projection::StagedFields,
    session::{ParameterPrepareError, ParameterWork, VerifiedControl},
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::{stream::FuturesUnordered, StreamExt};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, SampleIngress},
};
use ng_proto_iec61850::mms::model::Shape;
use ng_proto_iec61850::mms::{
    codec as mms, control,
    data::AccessResult,
    owner::{ReceiveOutcome, UnconfirmedFrame, WriteCompletion},
    report::{self, order, segments},
};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) struct ActiveSource {
    pub source_index: usize,
    pub source_epoch: u64,
    pub association: u64,
    pub started: Instant,
    pub assembler: segments::Assembler,
    pub order: order::Guard,
    pub scratch: StagedFields,
}

/// Immutable association binding shared by GI interleaving and the live reader.
pub(crate) struct Context<'a> {
    pub setups: &'a [ReportActivation],
    pub catalog: &'a MmsCatalog,
    pub ingress: &'a dyn SampleIngress,
    pub generation: IngressGeneration,
    pub limits: &'a Limits,
    pub codec_limits: mms::Limits,
}

/// The association's immutable report and parameter policy.
pub(crate) struct Policy<'a> {
    pub channel: &'a MmsChannel,
    pub parameters: &'a BTreeMap<i32, Shape>,
    pub controls: &'a Arc<BTreeMap<i32, VerifiedControl>>,
}

/// Route each unconfirmed frame by its wire binding before either owner consumes it.
pub(crate) fn route_unconfirmed(
    sources: &mut [ActiveSource],
    context: &Context<'_>,
    frame: UnconfirmedFrame<'_>,
    observed_at: Instant,
    received: DateTime<Utc>,
    co: &mut Vec<CoWork>,
) -> DriverResult<()> {
    if matches!(
        &frame.report().access,
        mms::VariableAccess::Named(mms::ObjectName::Vmd(name)) if name == "RPT"
    ) {
        context.route(sources, frame, observed_at, received)?;
        return Ok(());
    }
    let report = control::classify(frame.into_report())
        .map_err(error)?
        .ok_or_else(|| error("IEC control report lacks a control binding"))?;
    co_owner::route_report(co, &report)
}

impl Context<'_> {
    pub(crate) fn route(
        &self,
        sources: &mut [ActiveSource],
        frame: UnconfirmedFrame<'_>,
        observed_at: Instant,
        received: DateTime<Utc>,
    ) -> DriverResult<()> {
        let index = report_owner::source_index(frame.report(), self.catalog)?;
        let source = sources
            .get_mut(index)
            .ok_or_else(|| error("report source has no admitted GI baseline"))?;
        source.ingest(frame, observed_at, received, self)
    }
}

pub(crate) fn next_segment_deadline(
    sources: &mut [ActiveSource],
    now: Instant,
) -> DriverResult<Option<Instant>> {
    let mut next = None;
    for source in sources {
        source.expire(now)?;
        if let Some(deadline) = source.next_deadline()? {
            next = Some(next.map_or(deadline, |current: Instant| current.min(deadline)));
        }
    }
    Ok(next)
}

impl ActiveSource {
    fn elapsed_ms(&self, at: Instant) -> DriverResult<u64> {
        let elapsed = at
            .checked_duration_since(self.started)
            .ok_or_else(|| error("report observation preceded its GI source epoch"))?;
        u64::try_from(elapsed.as_millis()).map_err(|_| error("report monotonic duration overflow"))
    }

    pub(crate) fn next_deadline(&self) -> DriverResult<Option<Instant>> {
        self.assembler
            .next_deadline_ms()
            .map(|millis| {
                self.started
                    .checked_add(Duration::from_millis(millis))
                    .ok_or_else(|| error("report segment deadline overflow"))
            })
            .transpose()
    }

    pub(crate) fn expire(&mut self, at: Instant) -> DriverResult<()> {
        if let Some(cause) = self.assembler.expire(self.elapsed_ms(at)?).map_err(error)? {
            return Err(error(format!(
                "report segment source requires resynchronization: {cause:?}"
            )));
        }
        Ok(())
    }

    pub(crate) fn apply_complete(
        order: &mut order::Guard,
        scratch: &mut StagedFields,
        source_index: usize,
        source_epoch: u64,
        reports: &[report::Report<'_>],
        received: DateTime<Utc>,
        context: &Context<'_>,
    ) -> DriverResult<()> {
        let setup = context
            .setups
            .get(source_index)
            .ok_or_else(|| config_error("report source has no verified RCB setup"))?;
        let order::Outcome::Plan(plan) = order.plan(reports) else {
            return Err(error("report member ordering requires resynchronization"));
        };
        let mut decisions = plan.decisions().iter();
        for report in reports {
            for member in &report.members {
                let decision = decisions
                    .next()
                    .ok_or_else(|| error("report stream order decision count is short"))?;
                if decision.member_index != member.index {
                    return Err(error("report stream member and order decision differ"));
                }
                if matches!(member.value, AccessResult::Failure(_)) {
                    return Err(error(
                        "report member access failed; source requires resynchronization",
                    ));
                }
                if decision.disposition == order::Disposition::Use
                    && member
                        .reason
                        .as_ref()
                        .is_some_and(|reason| reason.general_interrogation)
                {
                    return Err(error(
                        "unsolicited GI cannot update a current report source",
                    ));
                }
            }
        }
        if decisions.next().is_some() {
            return Err(error("report stream order decision count is long"));
        }
        setup.projection.stage(
            reports,
            plan.decisions(),
            received,
            scratch,
            context.catalog,
        )?;
        let patches = setup.projection.take_patches(
            scratch,
            context.catalog,
            context.generation,
            source_epoch,
        )?;
        if !patches.data().is_empty() {
            let accepted = context
                .ingress
                .accept_patches(context.generation, patches.data())
                .map_err(|cause| error(format!("report host patch admission failed: {cause}")))?;
            if accepted.accepted_samples != patches.data().len() {
                return Err(error(
                    "report host receipt differs from projected patch count",
                ));
            }
        }
        plan.commit();
        Ok(())
    }

    pub(crate) fn ingest(
        &mut self,
        frame: UnconfirmedFrame<'_>,
        observed_at: Instant,
        received: DateTime<Utc>,
        context: &Context<'_>,
    ) -> DriverResult<()> {
        let setup = context
            .setups
            .get(self.source_index)
            .ok_or_else(|| config_error("report stream source has no verified RCB"))?;
        if self.source_index != setup.source_index || self.source_epoch != setup.source_epoch {
            return Err(config_error(
                "report stream source differs from its verified RCB",
            ));
        }
        let outcome = self
            .assembler
            .ingest(self.association, frame, self.elapsed_ms(observed_at)?)
            .map_err(error)?;
        match outcome {
            segments::Outcome::Pending => Ok(()),
            segments::Outcome::Single(report) => Self::apply_complete(
                &mut self.order,
                &mut self.scratch,
                self.source_index,
                self.source_epoch,
                std::slice::from_ref(&report),
                received,
                context,
            ),
            segments::Outcome::Segments(completed) => {
                let mut reports = Vec::new();
                reports
                    .try_reserve_exact(completed.len())
                    .map_err(|cause| {
                        error(format!("report segment decode allocation failed: {cause}"))
                    })?;
                for index in 0..completed.len() {
                    let bytes = completed
                        .frame(index)
                        .ok_or_else(|| error("complete report segment disappeared"))?;
                    let frame =
                        UnconfirmedFrame::decode(bytes, context.codec_limits, &mut budget()?)
                            .map_err(error)?;
                    reports.push(
                        report::decode(
                            frame.into_report(),
                            setup.projection.member_count(),
                            report::Limits {
                                max_members: context.limits.max_dataset_members,
                                max_binding_bytes: context.limits.max_schema_bytes,
                            },
                        )
                        .map_err(error)?,
                    );
                }
                Self::apply_complete(
                    &mut self.order,
                    &mut self.scratch,
                    self.source_index,
                    self.source_epoch,
                    &reports,
                    received,
                    context,
                )
            }
            segments::Outcome::ResyncRequired(cause) => Err(error(format!(
                "report segment source requires resynchronization: {cause:?}"
            ))),
        }
    }
}

pub(crate) async fn wait_for_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

enum ParameterEvent {
    Received(ng_gateway_sdk::error::DriverResult<(Bytes, ng_proto_iec61850::asn1::DecodeBudget)>),
    Written(ng_gateway_sdk::error::DriverResult<WriteStep>),
    SegmentDeadline,
}

async fn run_parameter(
    link: &mut Link,
    writer: &mut Writer,
    sources: &mut [ActiveSource],
    context: &Context<'_>,
    policy: &Policy<'_>,
    mut work: ParameterWork,
    cancel: &CancellationToken,
) -> DriverResult<()> {
    let outstanding = match link.outstanding_count() {
        Ok(outstanding) => outstanding,
        Err(cause) => {
            let summary = cause.to_string();
            work.fail(cause);
            return Err(error(format!(
                "IEC report association lost request ownership: {summary}"
            )));
        }
    };
    if outstanding != 0 {
        work.fail(error(
            "IEC parameter began with another outstanding report request",
        ));
        return Err(error("IEC report association has an unowned request"));
    }
    let mut pending = match work.prepare(
        link,
        policy.parameters,
        Duration::from_millis(policy.channel.connection_policy.read_timeout_ms),
    ) {
        Ok(pending) => pending,
        Err(ParameterPrepareError::Local(cause)) => {
            work.fail(cause);
            return Ok(());
        }
        Err(ParameterPrepareError::Association(cause)) => {
            let summary = cause.to_string();
            work.fail(cause);
            return Err(error(format!(
                "IEC parameter request preparation invalidated association: {summary}"
            )));
        }
    };
    let ticket = pending.ticket;
    let control_cancel = work.job.context.cancellation().clone();
    let result: DriverResult<Bytes> = async {
        let mut written = false;
        let mut early = None::<Bytes>;
        let mut interleaved_events = 0usize;
        let mut interleaved_bytes = 0usize;
        loop {
            if work.expired() {
                return Err(ng_gateway_sdk::error::DriverError::Timeout(Duration::ZERO));
            }
            let segment_due = next_segment_deadline(sources, Instant::now())?;
            let deadline = work.deadline();
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable),
                _ = control_cancel.cancelled() => return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable),
                _ = work.job.reply.closed() => return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable),
                _ = tokio::time::sleep_until(deadline.into()) => {
                    return Err(ng_gateway_sdk::error::DriverError::Timeout(Duration::ZERO));
                },
                _ = wait_for_deadline(segment_due) => ParameterEvent::SegmentDeadline,
                received = link.receive_mms() => ParameterEvent::Received(received),
                progress = writer.advance(&mut pending), if !written => ParameterEvent::Written(progress),
            };
            match event {
                ParameterEvent::SegmentDeadline => continue,
                ParameterEvent::Received(received) => {
                    let (raw, mut decode) = received?;
                    let observed_at = Instant::now();
                    let received_at = Utc::now();
                    match link.classify(&raw, &mut decode)? {
                        ReceiveOutcome::Matched { ticket: actual, .. } if actual == ticket => {
                            if !pending.started() || early.is_some() {
                                return Err(error("IEC parameter response lacks its sent request or repeats"));
                            }
                            if written {
                                return Ok(raw);
                            }
                            early = Some(raw);
                        }
                        ReceiveOutcome::Unconfirmed(frame) => {
                            interleaved_events = interleaved_events.saturating_add(1);
                            interleaved_bytes = interleaved_bytes.saturating_add(raw.len());
                            if interleaved_events > context.limits.max_interleaved_events
                                || interleaved_bytes > context.limits.max_interleaved_bytes
                            {
                                return Err(error("IEC parameter interleaved report budget exhausted"));
                            }
                            context.route(sources, frame, observed_at, received_at)?;
                        }
                        other => return Err(error(format!("unowned MMS event during IEC parameter Write: {other:?}"))),
                    }
                }
                ParameterEvent::Written(progress) => {
                    match progress? {
                        WriteStep::More => work.sent |= pending.started(),
                        WriteStep::Complete(actual) => {
                            if actual != ticket {
                                return Err(error("IEC parameter writer completed another ticket"));
                            }
                            work.sent = true;
                            let completion = link.written(ticket)?;
                            if !(completion == WriteCompletion::AwaitingResponse && early.is_none()
                                || completion == WriteCompletion::IgnoredRetired && early.is_some())
                            {
                                return Err(error("IEC parameter writer and response evidence disagree"));
                            }
                            written = true;
                            if let Some(raw) = early.take() {
                                return Ok(raw);
                            }
                        }
                    }
                }
            }
        }
    }
    .await;
    match result {
        Ok(raw) => {
            let pdu = match mms::decode(&raw, context.codec_limits, &mut budget()?) {
                Ok(pdu) => pdu,
                Err(cause) => {
                    work.fail(error(format!(
                        "IEC parameter response decode failed: {cause}"
                    )));
                    return Err(error(cause));
                }
            };
            work.response(pdu)
        }
        Err(cause) => {
            work.sent |= pending.started();
            let summary = cause.to_string();
            work.fail(cause);
            Err(error(format!(
                "IEC parameter exchange closed its association: {summary}"
            )))
        }
    }
}

enum ReportEvent {
    Shutdown,
    Wake,
    SegmentDeadline,
    ParameterDeadline,
    ControlDeadline,
    QueryDeadline,
    Health,
    Control(Option<ControlJob>),
    Query(Option<query_owner::Job>),
    Grant(DriverResult<()>),
    CoProgress(usize, DriverResult<()>),
    Received(DriverResult<(Bytes, ng_proto_iec61850::asn1::DecodeBudget)>),
    Written(DriverResult<WriteStep>),
}

pub(crate) struct Incoming<'a> {
    pub controls: &'a mut mpsc::Receiver<ControlJob>,
    pub queries: &'a mut mpsc::Receiver<query_owner::Job>,
}

pub(crate) async fn run(
    link: &mut Link,
    writer: &mut Writer,
    sources: &mut [ActiveSource],
    context: &Context<'_>,
    policy: &Policy<'_>,
    incoming: Incoming<'_>,
    cancel: &CancellationToken,
) -> DriverResult<()> {
    if sources.is_empty()
        || sources.len() != context.setups.len()
        || sources
            .iter()
            .zip(context.setups)
            .any(|(source, setup)| source.source_index != setup.source_index)
        || link.outstanding_count()? != 0
    {
        return Err(config_error("report stream lacks complete GI ownership"));
    }
    let interval = Duration::from_millis(policy.channel.config.limits.report_health_interval_ms);
    let mut next_health = Instant::now()
        .checked_add(interval)
        .ok_or_else(|| config_error("report health interval overflow"))?;
    let mut parameter = None::<ParameterWork>;
    let mut co = Vec::<CoWork>::new();
    let mut query = query_owner::Owner::new();
    let mut sending = None::<crate::association::PendingWrite>;
    let mut early_response = None::<(ng_proto_iec61850::mms::owner::Ticket, Bytes)>;
    let mut watchers = FuturesUnordered::new();
    let mut next_control_number = 1u8;
    let mut accepting_controls = true;
    let mut accepting_queries = true;
    let mut interleaved_events = 0usize;
    let mut interleaved_bytes = 0usize;
    let result = async {
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            link.check_security(cancel).await?;
            let sweep = link.expire()?;
            for retirement in sweep.retired {
                if query.retirement(retirement) {
                    continue;
                }
                let ticket = match retirement {
                    ng_proto_iec61850::mms::owner::Retirement::NotSent { ticket, .. }
                    | ng_proto_iec61850::mms::owner::Retirement::Unconfirmed { ticket, .. } => ticket,
                };
                if let Some(index) = co.iter().position(|work| work.ticket == Some(ticket)) {
                    co.remove(index).lost(DriverError::Timeout(Duration::ZERO));
                    return Err(error("IEC CO ticket expired during report ownership"));
                }
                return Err(error("report owner retired an unowned MMS ticket"));
            }
            if sweep.close_required {
                return Err(error("MMS retired-request grace closed report association"));
            }
            query.tick(link)?;
            if parameter.as_ref().is_some_and(ParameterWork::expired) {
                if let Some(work) = parameter.take() {
                    work.fail(DriverError::Timeout(Duration::ZERO));
                }
            }
            let mut index = 0;
            while index < co.len() {
                if !co[index].expired() {
                    index += 1;
                    continue;
                }
                if co[index].late_evidence_expired() {
                    let cancel_waiting = co[index].late_cancel_waiting();
                    co.remove(index);
                    if cancel_waiting {
                        return Err(error("IEC Cancel evidence window ended on report association"));
                    }
                    continue;
                }
                if co[index].expire() {
                    index += 1;
                    continue;
                }
                let outstanding = co[index].ticket.is_some();
                co.remove(index);
                if outstanding {
                    return Err(error("IEC CO deadline closed its report association"));
                }
            }
            if parameter.as_ref().is_some_and(ParameterWork::ready)
                && co.is_empty()
                && !query.in_flight()
                && sending.is_none()
                && link.outstanding_count()? == 0
            {
                if let Some(work) = parameter.take() {
                    run_parameter(link, writer, sources, context, policy, work, cancel).await?;
                }
                continue;
            }
            let health_due = Instant::now() >= next_health;
            if sending.is_none()
                && !(health_due && !query.in_flight() && report_health::can_scan(link, &co)?)
                && link.outstanding_count()? < usize::from(link.calling_window()?)
            {
                if let Some(index) = co.iter().position(CoWork::ready) {
                    match co[index].prepare(
                        link,
                        Duration::from_millis(policy.channel.connection_policy.read_timeout_ms),
                    ) {
                        Ok(pending) => {
                            sending = Some(pending);
                            let work = co.remove(index);
                            co.push(work);
                        }
                        Err(ParameterPrepareError::Local(cause)
                        | ParameterPrepareError::Association(cause)) => {
                            co.remove(index).lost(cause);
                            link.invalidate();
                            return Err(error("IEC CO request invalidated its report association"));
                        }
                    }
                }
            }
            // Control stages and due health sweeps take precedence over observations.
            if sending.is_none()
                && !(health_due && !query.in_flight() && report_health::can_scan(link, &co)?)
                && link.outstanding_count()? < usize::from(link.calling_window()?)
            {
                sending = query.prepare(link, Duration::from_millis(policy.channel.connection_policy.read_timeout_ms))?;
            }
            let segment_due = next_segment_deadline(sources, Instant::now())?;
            let co_deadline = co.iter().map(CoWork::deadline).min();
            let parameter_deadline = parameter.as_ref().map(ParameterWork::deadline);
            let retirement_deadline = link.next_retirement_deadline()?;
            let parameter_cancel = parameter
                .as_ref()
                .map(|work| work.job.context.cancellation().clone());
            let health_allowed = sending.is_none() && !query.in_flight() && report_health::can_scan(link, &co)?;
            let accept_control = accepting_controls
                && parameter.is_none()
                && co.len() < context.limits.max_pending_controls
                && Instant::now() < next_health;
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => ReportEvent::Shutdown,
                _ = async {
                    match parameter_cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => ReportEvent::Wake,
                Some(_) = watchers.next(), if !watchers.is_empty() => ReportEvent::Wake,
                _ = wait_for_deadline(segment_due) => ReportEvent::SegmentDeadline,
                _ = wait_for_deadline(parameter_deadline) => ReportEvent::ParameterDeadline,
                _ = wait_for_deadline(co_deadline) => ReportEvent::ControlDeadline,
                _ = wait_for_deadline(query.deadline()) => ReportEvent::QueryDeadline,
                _ = wait_for_deadline(retirement_deadline) => ReportEvent::Wake,
                _ = wait_for_deadline(link.next_security_deadline()) => ReportEvent::Wake,
                progress = co_owner::next_progress(&mut co) => ReportEvent::CoProgress(progress.0, progress.1),
                progress = async {
                    match sending.as_mut() {
                        Some(pending) => writer.advance(pending).await,
                        None => std::future::pending().await,
                    }
                } => ReportEvent::Written(progress),
                _ = tokio::time::sleep_until(next_health.into()), if health_allowed => ReportEvent::Health,
                received = link.receive_mms() => ReportEvent::Received(received),
                control = incoming.controls.recv(), if accept_control => ReportEvent::Control(control),
                observation = incoming.queries.recv(), if accepting_queries && query.len() < context.limits.max_pending_queries && Instant::now() < next_health => ReportEvent::Query(observation),
                grant = async {
                    match parameter.as_mut().and_then(|work| work.grant.as_mut()) {
                        Some(grant) => grant.await,
                        None => std::future::pending().await,
                    }
                } => ReportEvent::Grant(grant),
            };
            match event {
                ReportEvent::Shutdown => return Ok(()),
                ReportEvent::Wake
                | ReportEvent::SegmentDeadline
                | ReportEvent::ParameterDeadline
                | ReportEvent::ControlDeadline
                | ReportEvent::QueryDeadline => continue,
                ReportEvent::Query(job) => match job {
                    Some(job) => {
                        if let Some((cancel, done)) = query.admit(job, context.generation) {
                            watchers.push(crate::session::watch_work(cancel, done));
                        }
                    }
                    None => accepting_queries = false,
                },
                ReportEvent::Control(control) => match control {
                    Some(job) if job.context.target().generation != context.generation
                        || job.context.remaining().is_err()
                        || job.reply.is_closed() => {
                        if job.reply.send(Err(DriverError::ServiceUnavailable)).is_err() {
                            tracing::debug!("IEC control caller ended before report-owner admission");
                        }
                    }
                    Some(job) if job.point.downcast_ref::<ControlPoint>().is_some() => {
                        match prepare_co_job(&job, Arc::clone(policy.controls), next_control_number) {
                            Ok(prepared) => {
                                next_control_number = next_control_number.wrapping_add(1);
                                let mut work = CoWork::new(job, prepared,
                                    Duration::from_millis(context.limits.control_evidence_grace_ms));
                                if co.iter().any(|active| active.same_object(&work)) {
                                    work.lost(DriverError::InvalidStateError(
                                        "IEC CO object already has an active association owner".into()));
                                } else {
                                    watchers.push(crate::session::watch_work(work.cancellation().into(), work.done()));
                                    co.push(work);
                                }
                            }
                            Err(cause) => {
                                if job.reply.send(Err(cause)).is_err() {
                                    tracing::debug!("IEC CO validation caller already ended");
                                }
                            }
                        }
                    }
                    Some(job) => match ParameterWork::validate_job(&job, policy.parameters) {
                        Ok(point) => parameter = Some(ParameterWork::new(job, point)),
                        Err(cause) => {
                            if job.reply.send(Err(cause)).is_err() {
                                tracing::debug!("IEC parameter validation caller already ended");
                            }
                        }
                    },
                    None => accepting_controls = false,
                },
                ReportEvent::Grant(result) => {
                    if let Some(work) = parameter.as_mut() {
                        work.grant = None;
                    }
                    if let Err(cause) = result {
                        if let Some(work) = parameter.take() {
                            work.fail(cause);
                        }
                    }
                }
                ReportEvent::CoProgress(index, result) => {
                    let completed = co.get_mut(index)
                        .ok_or_else(|| error("IEC CO progress lost its report owner"))?
                        .progress_completed(result)?;
                    if let Some(outcome) = completed {
                        co.remove(index).respond(Ok(outcome));
                    } else {
                        let work = co.remove(index);
                        co.push(work);
                    }
                }
                ReportEvent::Health => {
                    let mut health = report_health::Owner {
                        link, writer, sources, context, channel: policy.channel,
                        co: &mut co, cancel,
                    };
                    health.scan().await?;
                    next_health = Instant::now().checked_add(interval)
                        .ok_or_else(|| config_error("report health interval overflow"))?;
                }
                ReportEvent::Received(received) => {
                    let (raw, mut decode) = received?;
                    let observed_at = Instant::now();
                    let received_at = Utc::now();
                    match link.classify(&raw, &mut decode)? {
                        ReceiveOutcome::Matched { ticket, pdu } => {
                            interleaved_events = 0;
                            interleaved_bytes = 0;
                            if sending.as_ref().is_some_and(|pending| pending.ticket == ticket) {
                                if !sending.as_ref().is_some_and(crate::association::PendingWrite::started)
                                    || early_response.is_some() {
                                    return Err(error("IEC CO response preceded its sent request or repeated"));
                                }
                                if let Some(work) = co.iter_mut().find(|work| work.ticket == Some(ticket)) {
                                    work.send_started()?;
                                } else if !query.owns(ticket) {
                                    return Err(error("MMS writer has no owning work"));
                                }
                                early_response = Some((ticket, raw));
                            } else if !query.response(ticket, &pdu)? && !co_owner::resolve_response(&mut co, ticket, &pdu)? {
                                return Err(error("report association received an unowned confirmed response"));
                            }
                        }
                        ReceiveOutcome::Unconfirmed(frame) => {
                            if let Some(pending) = sending.as_ref().filter(|pending| pending.started()) {
                                if let Some(work) = co.iter_mut().find(|work| work.ticket == Some(pending.ticket)) {
                                    work.send_started()?;
                                }
                            }
                            if co.iter().any(|work| work.ticket.is_some()) || !query.is_empty() {
                                interleaved_events = interleaved_events.saturating_add(1);
                                interleaved_bytes = interleaved_bytes.saturating_add(raw.len());
                                if interleaved_events > context.limits.max_interleaved_events
                                    || interleaved_bytes > context.limits.max_interleaved_bytes {
                                    return Err(error("IEC CO interleaved report budget exhausted"));
                                }
                            } else {
                                interleaved_events = 0;
                                interleaved_bytes = 0;
                            }
                            route_unconfirmed(sources, context, frame, observed_at, received_at, &mut co)?;
                        }
                        ReceiveOutcome::Late { invoke_id, .. } => {
                            query.late(invoke_id);
                            interleaved_events = interleaved_events.saturating_add(1);
                            interleaved_bytes = interleaved_bytes.saturating_add(raw.len());
                            if interleaved_events > context.limits.max_interleaved_events
                                || interleaved_bytes > context.limits.max_interleaved_bytes {
                                return Err(error("report association late-response budget exhausted"));
                            }
                            tracing::warn!(invoke_id, "late MMS response ignored by report owner");
                        }
                        other => return Err(error(format!("report stream received an unowned MMS event: {other:?}"))),
                    }
                }
                ReportEvent::Written(progress) => match progress {
                    Ok(WriteStep::More) => {
                        if let Some(pending) = sending.as_ref().filter(|pending| pending.started()) {
                            if let Some(work) = co.iter_mut().find(|work| work.ticket == Some(pending.ticket)) {
                                work.send_started()?;
                            } else if !query.owns(pending.ticket) {
                                return Err(error("MMS writer has no owning work"));
                            }
                        }
                    }
                    Ok(WriteStep::Complete(ticket)) => {
                        if let Some(work) = co.iter_mut().find(|work| work.ticket == Some(ticket)) {
                            work.sent()?;
                        } else if !query.owns(ticket) {
                            return Err(error("MMS writer completed an unowned ticket"));
                        }
                        let retired_query = query.retired(ticket);
                        let completion = link.written(ticket)?;
                        let early = early_response.take();
                        if !(completion == WriteCompletion::AwaitingResponse && early.is_none()
                            || completion == WriteCompletion::IgnoredRetired && (early.is_some() || retired_query)) {
                            return Err(error("IEC CO writer and response evidence disagree"));
                        }
                        sending = None;
                        if let Some((actual, raw)) = early {
                            if actual != ticket {
                                return Err(error("IEC CO early response belongs to another writer"));
                            }
                            let pdu = mms::decode(&raw, context.codec_limits, &mut budget()?).map_err(error)?;
                            if !query.response(ticket, &pdu)? && !co_owner::resolve_response(&mut co, ticket, &pdu)? {
                                return Err(error("IEC CO early response has no owning work"));
                            }
                        }
                    }
                    Err(cause) => {
                        if let Some(pending) = sending.as_ref().filter(|pending| pending.started()) {
                            if let Some(work) = co.iter_mut().find(|work| work.ticket == Some(pending.ticket)) {
                                let _ = work.send_started();
                            }
                        }
                        return Err(error(format!("IEC CO writer failed: {cause}")));
                    }
                },
            }
        }
    }
    .await;
    query_owner::close(incoming.queries);
    if let Some(work) = parameter.take() {
        work.fail(DriverError::ServiceUnavailable);
    }
    for mut work in co.drain(..) {
        work.lost(DriverError::ServiceUnavailable);
    }
    drop(watchers);
    drop(sending);
    drop(early_response);
    result
}
