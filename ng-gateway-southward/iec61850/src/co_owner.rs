//! One engineered CO intent compiled against this association's online type.

use crate::{
    association::{Link, PendingWrite, RequestDeadlines},
    config::{config_error, selector, SboClass},
    handle::{unconfirmed, ControlJob},
    mapping::ScalarCodec,
    model::ControlPoint,
    session::{ParameterPrepareError, VerifiedControl},
};
use mms::Pdu;
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    value::{text::BoundedText, NGValue},
};
use ng_gateway_sdk::{
    control::{self, ControlContext, ControlOutcome},
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::mms::{
    codec::{self as mms, Request},
    control::{
        layout::{CheckedPhase, Checks, ControlFields, Model, TimestampKind},
        operation::{Effect, Operation, SendPhase, Stage},
        ControlReport, ControlTimestamp, Origin,
    },
    owner::Ticket,
};
use oneshot::Sender;
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    future::{poll_fn, Future},
    pin::Pin,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{oneshot, OwnedSemaphorePermit};
use tokio_util::sync::CancellationToken;

/// Borrowed request plan; owned origin bytes are validated once per intent.
pub(crate) struct CoIntent<'a> {
    point: &'a ControlPoint,
    verified: &'a VerifiedControl,
    value: &'a NGValue,
    origin_identifier: Vec<u8>,
}

impl<'a> CoIntent<'a> {
    pub(crate) fn new(
        point: &'a ControlPoint,
        verified: &'a VerifiedControl,
        value: &'a NGValue,
    ) -> DriverResult<Self> {
        if value.data_type() != point.data_type
            || Model::try_from(point.config.expected_control_model)
                .map_err(|cause| config_error(cause.to_string()))?
                != verified.layout.model()
        {
            return Err(config_error(
                "IEC control intent differs from the verified online model or value type",
            ));
        }
        ScalarCodec {
            shape: &verified.value_shape,
        }
        .encode_write(value)?;
        let origin_identifier = selector(&point.config.origin_identifier_hex, 64)?;
        if !verified
            .layout
            .operate()
            .accepts_origin_identifier(origin_identifier.len())
        {
            return Err(config_error(
                "IEC control origin differs from its online OctetString type",
            ));
        }
        Ok(Self {
            point,
            verified,
            value,
            origin_identifier,
        })
    }

    pub(crate) fn initial_phase(&self) -> SendPhase {
        match self.verified.layout.model() {
            Model::DirectNormal | Model::DirectEnhanced => SendPhase::Operate,
            Model::SelectNormal => SendPhase::Select,
            Model::SelectEnhanced => SendPhase::SelectWithValue,
        }
    }

    pub(crate) fn control_number(&self, next: u8) -> Option<u8> {
        self.verified
            .layout
            .operate()
            .has_control_number()
            .then_some(next)
    }

    pub(crate) fn timestamp_kind(&self) -> TimestampKind {
        self.verified.layout.operate().timestamp()
    }

    pub(crate) fn binding(&self, authority_id: PhysicalAuthorityId) -> ControlBinding {
        ControlBinding {
            authority_id,
            footprints: vec![ControlFootprint::Object {
                space: "iec61850.mms.control".into(),
                key: format!(
                    "{}/{}",
                    self.point.object.domain(),
                    self.point.object.item()
                ),
            }],
            requires_termination: matches!(
                self.verified.layout.model(),
                Model::DirectEnhanced | Model::SelectEnhanced
            ),
            requires_release: self.point.config.sbo_class == Some(SboClass::OperateMany),
        }
    }

    pub(crate) fn operation(
        &self,
        control_number: Option<u8>,
        timestamp: ControlTimestamp,
    ) -> DriverResult<Operation> {
        Operation::new(
            &self.verified.layout,
            &Origin {
                category: self.point.config.origin_category,
                identifier: Cow::Borrowed(&self.origin_identifier),
            },
            control_number,
            timestamp,
            self.point.config.test,
            self.checks(),
        )
        .map_err(|cause| config_error(cause.to_string()))
    }

    pub(crate) fn request(
        &self,
        phase: SendPhase,
        control_number: Option<u8>,
        timestamp: ControlTimestamp,
    ) -> DriverResult<Request<'_>> {
        let layout = &self.verified.layout;
        let request = match phase {
            SendPhase::Select => layout.select(),
            SendPhase::SelectWithValue => layout.checked_write(
                CheckedPhase::SelectWithValue,
                self.fields(control_number, timestamp)?,
                self.checks(),
            ),
            SendPhase::Operate => layout.checked_write(
                CheckedPhase::Operate,
                self.fields(control_number, timestamp)?,
                self.checks(),
            ),
            SendPhase::Cancel => layout.cancel(self.fields(control_number, timestamp)?),
        };
        request.map_err(|cause| config_error(cause.to_string()))
    }

    fn fields(
        &self,
        control_number: Option<u8>,
        timestamp: ControlTimestamp,
    ) -> DriverResult<ControlFields<'_>> {
        Ok(ControlFields {
            value: ScalarCodec {
                shape: &self.verified.value_shape,
            }
            .encode_write(self.value)?,
            origin: Origin {
                category: self.point.config.origin_category,
                identifier: Cow::Borrowed(&self.origin_identifier),
            },
            control_number,
            timestamp,
            test: self.point.config.test,
        })
    }

    fn checks(&self) -> Checks {
        Checks {
            synchronism: self.point.config.synchronism_check,
            interlocking: self.point.config.interlocking_check,
        }
    }
}

pub(crate) struct PreparedCo {
    point: Arc<ControlPoint>,
    verified: Arc<BTreeMap<i32, VerifiedControl>>,
    operation: Operation,
    phase: SendPhase,
    control_number: Option<u8>,
    timestamp: ControlTimestamp,
}

pub(crate) fn prepare_job(
    job: &ControlJob,
    verified: Arc<BTreeMap<i32, VerifiedControl>>,
    next_control_number: u8,
) -> DriverResult<PreparedCo> {
    let point = Arc::clone(&job.point)
        .downcast_arc::<ControlPoint>()
        .map_err(|_| config_error("IEC CO job has another point purpose"))?;
    let online = verified
        .get(&point.id)
        .ok_or_else(|| config_error("IEC CO object has no verified online layout"))?;
    let plan = CoIntent::new(&point, online, &job.value)?;
    let control_number = plan.control_number(next_control_number);
    let timestamp = current_timestamp(plan.timestamp_kind())?;
    let operation = plan.operation(control_number, timestamp)?;
    let phase = plan.initial_phase();
    Ok(PreparedCo {
        point,
        verified,
        operation,
        phase,
        control_number,
        timestamp,
    })
}

fn current_timestamp(kind: TimestampKind) -> DriverResult<ControlTimestamp> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|cause| config_error(format!("IEC control clock preceded Unix epoch: {cause}")))?;
    match kind {
        TimestampKind::Utc => {
            let seconds = u32::try_from(now.as_secs())
                .map_err(|_| config_error("IEC UTC control timestamp exceeds 32-bit seconds"))?;
            let fraction = (u64::from(now.subsec_nanos()) * (1 << 24)) / 1_000_000_000;
            let fraction = u32::try_from(fraction)
                .map_err(|_| config_error("IEC control fractional second overflow"))?;
            let mut bytes = [0; 8];
            bytes[..4].copy_from_slice(&seconds.to_be_bytes());
            bytes[4..7].copy_from_slice(&fraction.to_be_bytes()[1..4]);
            // No external synchronization or accuracy evidence exists yet.
            bytes[7] = 0x3f;
            Ok(ControlTimestamp::Utc(bytes))
        }
        TimestampKind::Binary => {
            const EPOCH_MS: u128 = 441_763_200_000;
            const DAY_MS: u128 = 86_400_000;
            let elapsed = now
                .as_millis()
                .checked_sub(EPOCH_MS)
                .ok_or_else(|| config_error("IEC BinaryTime preceded its 1984 epoch"))?;
            let days = u16::try_from(elapsed / DAY_MS)
                .map_err(|_| config_error("IEC BinaryTime date exceeds 16-bit day count"))?;
            let millis = u32::try_from(elapsed % DAY_MS)
                .map_err(|_| config_error("IEC BinaryTime millisecond overflow"))?;
            let mut bytes = [0; 6];
            bytes[..4].copy_from_slice(&millis.to_be_bytes());
            bytes[4..].copy_from_slice(&days.to_be_bytes());
            Ok(ControlTimestamp::Binary(bytes))
        }
    }
}

#[derive(Clone, Copy)]
enum ProgressKind {
    Grant(SendPhase),
    Selected,
    Accepted,
    Terminated(bool),
    Retained,
    Released,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LateEvidence {
    Termination,
    Cancel,
}

pub(crate) struct CoWork {
    point: Arc<ControlPoint>,
    verified: Arc<BTreeMap<i32, VerifiedControl>>,
    value: NGValue,
    context: ControlContext,
    reply: Option<Sender<DriverResult<ControlOutcome>>>,
    payload_quota: Option<OwnedSemaphorePermit>,
    count_quota: Option<OwnedSemaphorePermit>,
    operation: Operation,
    control_number: Option<u8>,
    timestamp: ControlTimestamp,
    phase: SendPhase,
    pub(crate) progress: Option<Pin<Box<dyn Future<Output = DriverResult<()>> + Send>>>,
    progress_kind: Option<ProgressKind>,
    pub(crate) ticket: Option<Ticket>,
    phase_started: bool,
    bytes_may_have_left: bool,
    wire_deadline: Option<Instant>,
    selection_deadline: Option<Instant>,
    termination_deadline: Option<Instant>,
    evidence_grace: Duration,
    evidence_deadline: Option<Instant>,
    late_evidence: Option<LateEvidence>,
    cancel_reason: Option<String>,
    retained_outcome: Option<ControlOutcome>,
    done: CancellationToken,
}

impl CoWork {
    pub(crate) fn new(job: ControlJob, prepared: PreparedCo, evidence_grace: Duration) -> Self {
        let ControlJob {
            point,
            value,
            context,
            reply,
            payload_quota,
            count_quota,
        } = job;
        drop(point);
        let phase = prepared.phase;
        let mut work = Self {
            point: prepared.point,
            verified: prepared.verified,
            value,
            context,
            reply: Some(reply),
            payload_quota: Some(payload_quota),
            count_quota: Some(count_quota),
            operation: prepared.operation,
            control_number: prepared.control_number,
            timestamp: prepared.timestamp,
            phase,
            progress: None,
            progress_kind: None,
            ticket: None,
            phase_started: false,
            bytes_may_have_left: false,
            wire_deadline: None,
            selection_deadline: None,
            termination_deadline: None,
            evidence_grace,
            evidence_deadline: None,
            late_evidence: None,
            cancel_reason: None,
            retained_outcome: None,
            done: CancellationToken::new(),
        };
        work.start_grant(phase, Some(work.completion_bound()));
        work
    }

    /// Enhanced control can retain a verified Operate response until selection release.
    /// Include both complete native diagnoses and a bounded cancellation reason.
    fn completion_bound(&self) -> Value {
        let diagnosis = [i32::MIN, i32::MIN];
        let report = json!({
            "protocol":"iec61850.mms","service":"CommandTermination",
            "domain":self.point.object.domain(),"object":self.point.object.item(),
            "controlNumber":u8::MAX,"selectionDiagnosis":diagnosis,
            "operateDiagnosis":diagnosis,"cancelDiagnosis":diagnosis,
            "succeeded":false,"configEpoch":u64::MAX.to_string(),"sessionEpoch":u64::MAX.to_string(),
        });
        let mut release = report.clone();
        release["cancelReason"] = json!("x".repeat(control::DIAGNOSTIC_BYTES));
        json!({"termination":report,"selectionRelease":release})
    }

    fn start_grant(&mut self, phase: SendPhase, preflight: Option<Value>) {
        let context = self.context.clone();
        let host_phase = match phase {
            SendPhase::Select => ControlSendPhase::Select,
            SendPhase::SelectWithValue => ControlSendPhase::SelectWithValue,
            SendPhase::Operate => ControlSendPhase::Operate,
            SendPhase::Cancel => ControlSendPhase::Cancel,
        };
        self.progress = Some(Box::pin(async move {
            if let Some(bound) = preflight {
                context.preflight_batch(bound).await?;
            }
            context.before_send(host_phase).await
        }));
        self.progress_kind = Some(ProgressKind::Grant(phase));
    }

    fn start_record(&mut self, kind: ProgressKind, evidence: Value) {
        if matches!(kind, ProgressKind::Terminated(_))
            || (self.late_evidence == Some(LateEvidence::Cancel)
                && matches!(kind, ProgressKind::Released | ProgressKind::Cancelled))
        {
            self.evidence_deadline = Instant::now().checked_add(self.evidence_grace);
        }
        let context = self.context.clone();
        self.progress = Some(Box::pin(async move {
            match kind {
                ProgressKind::Selected => context.selected(evidence).await,
                ProgressKind::Accepted => context.awaiting_termination(evidence).await,
                ProgressKind::Terminated(succeeded) => {
                    context.terminated(succeeded.into(), evidence).await
                }
                ProgressKind::Released => context.selection_released(evidence).await,
                ProgressKind::Cancelled => context.selection_cancelled(evidence).await,
                ProgressKind::Retained => Err(DriverError::InvalidStateError(
                    "IEC CO retained result needs its recorded outcome".into(),
                )),
                ProgressKind::Grant(_) => Err(DriverError::InvalidStateError(
                    "IEC CO grant is not a record event".into(),
                )),
            }
        }));
        self.progress_kind = Some(kind);
    }

    fn start_release_pending(&mut self, outcome: ControlOutcome) {
        let context = self.context.clone();
        self.retained_outcome = Some(outcome.clone());
        self.progress = Some(Box::pin(
            async move { context.release_pending(outcome).await },
        ));
        self.progress_kind = Some(ProgressKind::Retained);
    }

    fn requires_release(&self) -> bool {
        self.point.config.sbo_class == Some(SboClass::OperateMany)
    }

    pub(crate) fn deadline(&self) -> Instant {
        if self.late_evidence.is_some()
            || matches!(self.progress_kind, Some(ProgressKind::Terminated(_)))
        {
            return self.evidence_deadline.unwrap_or(self.context.deadline());
        }
        self.wire_deadline
            .into_iter()
            .chain(self.selection_deadline)
            .chain(self.termination_deadline)
            .fold(self.context.deadline(), Instant::min)
    }

    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.context.cancellation().clone()
    }

    pub(crate) fn done(&self) -> CancellationToken {
        self.done.clone()
    }

    pub(crate) fn same_object(&self, other: &Self) -> bool {
        self.point.object.domain() == other.point.object.domain()
            && self.point.object.item() == other.point.object.item()
    }

    pub(crate) fn owns_report_identity(&self, report: &ControlReport<'_>) -> bool {
        self.operation.owns_report_identity(report)
    }

    pub(crate) fn allows_health_scan(&self) -> bool {
        // A health Read can occupy the only negotiated MMS calling slot. An
        // operate-many result still needs an independently granted Cancel on
        // this association, so retain the slot until release or expiry. Once
        // the original deadline has passed, late evidence cannot grant Cancel.
        if self.requires_release() && self.late_evidence != Some(LateEvidence::Termination) {
            return false;
        }
        self.ticket.is_none()
            && (matches!(
                self.operation.stage(),
                Stage::AcceptedAwaitRecord | Stage::AwaitTermination | Stage::Finished(_)
            ) || self.late_evidence == Some(LateEvidence::Termination))
    }

    /// A completed Cancel request has no next MMS control phase to send.
    /// Its outstanding response may share a wider calling window with RCB Read.
    pub(crate) fn terminal_cancel_in_flight(&self) -> bool {
        self.ticket.is_some()
            && self.phase == SendPhase::Cancel
            && self.operation.stage() == Stage::AwaitResponse(SendPhase::Cancel)
    }

    fn expiration_cause(&self) -> DriverError {
        if Instant::now() >= self.deadline() {
            DriverError::Timeout(Duration::ZERO)
        } else {
            DriverError::ServiceUnavailable
        }
    }

    pub(crate) fn expired(&self) -> bool {
        let recording_termination = matches!(self.progress_kind, Some(ProgressKind::Terminated(_)));
        Instant::now() >= self.deadline()
            || (self.late_evidence.is_none()
                && !recording_termination
                && (self.context.cancellation().is_cancelled()
                    || self.reply.as_ref().is_some_and(Sender::is_closed)))
    }

    /// Keep the same association and original correlation after the caller expires.
    /// A verified late termination may still resolve the durable unknown state.
    fn retain_late_termination(&mut self, cause: &DriverError) -> bool {
        if self.late_evidence.is_some()
            || self.ticket.is_some()
            || self.progress.is_some()
            || self.operation.stage() != Stage::AwaitTermination
        {
            return false;
        }
        let Some(deadline) = Instant::now().checked_add(self.evidence_grace) else {
            return false;
        };
        if self.operation.lost(true) != Effect::Indeterminate {
            return false;
        }
        self.late_evidence = Some(LateEvidence::Termination);
        self.evidence_deadline = Some(deadline);
        self.respond(Ok(unconfirmed(format_args!(
            "IEC CO termination is outstanding after the control deadline: {cause}"
        ))));
        true
    }

    /// Cancel was fully sent under a durable grant. Keep its invoke ID on the
    /// original association so a later positive response can prove release.
    fn retain_late_cancel(&mut self, cause: &DriverError) -> bool {
        if self.late_evidence.is_some()
            || self.ticket.is_none()
            || self.progress.is_some()
            || self.operation.stage() != Stage::AwaitResponse(SendPhase::Cancel)
        {
            return false;
        }
        let Some(deadline) = self.context.deadline().checked_add(self.evidence_grace) else {
            return false;
        };
        if Instant::now() >= deadline {
            return false;
        }
        self.late_evidence = Some(LateEvidence::Cancel);
        self.evidence_deadline = Some(deadline);
        self.respond(Ok(unconfirmed(format_args!(
            "IEC Cancel response is outstanding after the control deadline: {cause}"
        ))));
        true
    }

    /// Return true only when this attempt still owns a bounded late-evidence window.
    pub(crate) fn expire(&mut self) -> bool {
        let cause = self.expiration_cause();
        if self.retain_late_termination(&cause) || self.retain_late_cancel(&cause) {
            true
        } else {
            self.lost(cause);
            false
        }
    }

    pub(crate) fn late_evidence_expired(&self) -> bool {
        self.late_evidence.is_some() && Instant::now() >= self.deadline()
    }

    pub(crate) fn late_cancel_waiting(&self) -> bool {
        self.late_evidence == Some(LateEvidence::Cancel)
    }

    pub(crate) fn ready(&self) -> bool {
        self.progress.is_none()
            && self.ticket.is_none()
            && matches!(self.operation.stage(), Stage::Granted(_))
    }

    pub(crate) fn prepare(
        &mut self,
        link: &mut Link,
        read_timeout: Duration,
    ) -> Result<PendingWrite, ParameterPrepareError> {
        self.context
            .remaining()
            .map_err(ParameterPrepareError::Local)?;
        let online = self.verified.get(&self.point.id).ok_or_else(|| {
            ParameterPrepareError::Local(config_error("IEC CO layout disappeared"))
        })?;
        let plan = CoIntent::new(&self.point, online, &self.value)
            .map_err(ParameterPrepareError::Local)?;
        let request = plan
            .request(self.phase, self.control_number, self.timestamp)
            .map_err(ParameterPrepareError::Local)?;
        let send_deadline = Instant::now()
            .checked_add(read_timeout)
            .ok_or_else(|| {
                ParameterPrepareError::Local(config_error("IEC CO request deadline overflow"))
            })?
            .min(self.context.deadline())
            .min(self.selection_deadline.unwrap_or(self.context.deadline()));
        let response_deadline = if self.phase == SendPhase::Cancel {
            self.context
                .deadline()
                .checked_add(self.evidence_grace)
                .ok_or_else(|| {
                    ParameterPrepareError::Local(config_error(
                        "IEC Cancel evidence deadline overflow",
                    ))
                })?
        } else {
            send_deadline
        };
        let pending = link
            .prepare_request(
                &request,
                RequestDeadlines {
                    send: send_deadline,
                    response: response_deadline,
                },
            )
            .map_err(ParameterPrepareError::Association)?;
        self.ticket = Some(pending.ticket);
        self.wire_deadline = Some(response_deadline);
        Ok(pending)
    }

    pub(crate) fn send_started(&mut self) -> DriverResult<()> {
        if !self.phase_started {
            if matches!(self.phase, SendPhase::Operate | SendPhase::Cancel) {
                self.selection_deadline = None;
            }
            self.operation
                .send_started(self.phase)
                .map_err(|cause| config_error(cause.to_string()))?;
            self.phase_started = true;
            self.bytes_may_have_left = true;
        }
        Ok(())
    }

    pub(crate) fn sent(&mut self) -> DriverResult<()> {
        self.send_started()?;
        self.operation
            .sent(self.phase)
            .map_err(|cause| config_error(cause.to_string()))
    }

    pub(crate) fn response(&mut self, pdu: &Pdu<'_>) -> DriverResult<Option<ControlOutcome>> {
        self.ticket = None;
        self.wire_deadline = None;
        self.phase_started = false;
        let effect = match pdu {
            Pdu::Response { service, .. } => self
                .operation
                .response(service)
                .map_err(|cause| config_error(cause.to_string()))?,
            Pdu::ConfirmedError { .. } | Pdu::Reject(_) => self
                .operation
                .service_rejected()
                .map_err(|cause| config_error(cause.to_string()))?,
            _ => return Err(config_error("IEC CO received another MMS service outcome")),
        };
        self.effect(effect)
    }

    pub(crate) fn observe(
        &mut self,
        report: &ControlReport<'_>,
    ) -> DriverResult<Option<ControlOutcome>> {
        let online = self
            .verified
            .get(&self.point.id)
            .ok_or_else(|| config_error("IEC CO layout disappeared"))?;
        let value = ScalarCodec {
            shape: &online.value_shape,
        }
        .encode_write(&self.value)?;
        let effect = self
            .operation
            .observe(report, &value)
            .map_err(|cause| config_error(cause.to_string()))?;
        self.effect(effect)
    }

    pub(crate) fn progress_completed(
        &mut self,
        result: DriverResult<()>,
    ) -> DriverResult<Option<ControlOutcome>> {
        self.progress = None;
        let kind = self
            .progress_kind
            .take()
            .ok_or_else(|| config_error("IEC CO progress has no pending host stage"))?;
        if let Err(cause) = result {
            if matches!(kind, ProgressKind::Grant(SendPhase::Operate))
                && self.operation.stage() == Stage::AwaitGrant(SendPhase::Operate)
                && self
                    .selection_deadline
                    .is_some_and(|deadline| Instant::now() < deadline)
                && self.context.remaining().is_ok()
            {
                self.operation
                    .request_cancel()
                    .map_err(|error| config_error(error.to_string()))?;
                let prefix = BoundedText::<4096>::prefix(format_args!("{cause}"), 1024)
                    .map_err(|_| DriverError::DataAdmission)?;
                let prefix = <&str>::try_from(&prefix).map_err(|_| DriverError::DataAdmission)?;
                let diagnostic = self
                    .context
                    .receiving()
                    .format(format_args!("{prefix}"))
                    .map_err(|_| DriverError::DataAdmission)?;
                // CancelAccepted's one existing Value projection clones this String.
                // Reserve that simultaneous copy before retaining the original reason.
                self.context
                    .receiving()
                    .grow(diagnostic.capacity())
                    .map_err(|_| DriverError::DataAdmission)?;
                self.cancel_reason = Some(control::control_diagnostic(diagnostic));
                self.start_grant(SendPhase::Cancel, None);
                return Ok(None);
            }
            return Err(cause);
        }
        match kind {
            ProgressKind::Grant(phase) => {
                self.operation
                    .granted(phase)
                    .map_err(|cause| config_error(cause.to_string()))?;
                self.phase = phase;
                Ok(None)
            }
            ProgressKind::Selected => {
                self.operation
                    .selected_recorded()
                    .map_err(|cause| config_error(cause.to_string()))?;
                self.start_grant(SendPhase::Operate, None);
                Ok(None)
            }
            ProgressKind::Accepted => {
                let effect = self
                    .operation
                    .accepted_recorded()
                    .map_err(|cause| config_error(cause.to_string()))?;
                self.effect(effect)
            }
            ProgressKind::Terminated(succeeded) => {
                let outcome = if succeeded {
                    ControlOutcome::ProtocolSucceeded {
                        evidence: self.evidence("CommandTermination", Some(succeeded)),
                        response: None,
                    }
                } else {
                    ControlOutcome::ProtocolRejected {
                        evidence: self.evidence("CommandTermination", Some(succeeded)),
                    }
                };
                if !self.requires_release() {
                    return Ok(Some(outcome));
                }
                if self.operation.stage() == Stage::Indeterminate {
                    return Ok(Some(ControlOutcome::Indeterminate {
                        reason: "Verified late termination retained, but the operate-many selection cannot be released after the deadline".into(),
                        evidence: Some(self.evidence("SelectionHeld", Some(succeeded))),
                    }));
                }
                self.retained_outcome = Some(outcome);
                self.operation
                    .request_release_after_operate()
                    .map_err(|cause| config_error(cause.to_string()))?;
                self.start_grant(SendPhase::Cancel, None);
                Ok(None)
            }
            ProgressKind::Retained => {
                self.operation
                    .request_release_after_operate()
                    .map_err(|cause| config_error(cause.to_string()))?;
                self.start_grant(SendPhase::Cancel, None);
                Ok(None)
            }
            ProgressKind::Released => self.released_outcome().map(Some),
            ProgressKind::Cancelled => Ok(Some(ControlOutcome::SelectionCancelled {
                evidence: self.evidence("CancelAccepted", None),
            })),
        }
    }

    fn released_outcome(&mut self) -> DriverResult<ControlOutcome> {
        let release = self.evidence("CancelAccepted", None);
        let original = self.retained_outcome.take().ok_or_else(|| {
            config_error("IEC CO released a selection without its recorded Operate result")
        })?;
        Ok(match original {
            ControlOutcome::ServiceAccepted { response } => ControlOutcome::ServiceAccepted {
                response: Some(json!({"operate":response,"selectionRelease":release})),
            },
            ControlOutcome::ProtocolSucceeded { evidence, response } => {
                ControlOutcome::ProtocolSucceeded {
                    evidence: json!({"termination":evidence,"selectionRelease":release}),
                    response,
                }
            }
            ControlOutcome::ProtocolRejected { evidence } => ControlOutcome::ProtocolRejected {
                evidence: json!({"rejection":evidence,"selectionRelease":release}),
            },
            _ => {
                return Err(config_error(
                    "IEC CO release retained another protocol result kind",
                ));
            }
        })
    }

    fn effect(&mut self, effect: Effect) -> DriverResult<Option<ControlOutcome>> {
        Ok(match effect {
            Effect::Selected => {
                let timeout =
                    self.point.config.selection_timeout_ms.ok_or_else(|| {
                        config_error("selected CO object lacks selection deadline")
                    })?;
                self.selection_deadline = Some(
                    Instant::now()
                        .checked_add(Duration::from_millis(timeout))
                        .ok_or_else(|| config_error("IEC selection deadline overflow"))?,
                );
                self.start_record(ProgressKind::Selected, self.evidence("Select", None));
                None
            }
            Effect::AwaitingTermination => {
                if matches!(self.operation.stage(), Stage::AcceptedAwaitRecord) {
                    let timeout = self.point.config.termination_timeout_ms.ok_or_else(|| {
                        config_error("enhanced CO object lacks termination deadline")
                    })?;
                    self.termination_deadline = Some(
                        Instant::now()
                            .checked_add(Duration::from_millis(timeout))
                            .ok_or_else(|| config_error("IEC termination deadline overflow"))?,
                    );
                    self.start_record(
                        ProgressKind::Accepted,
                        self.evidence("OperateAccepted", None),
                    );
                }
                None
            }
            Effect::Terminated { succeeded } | Effect::LateTermination { succeeded } => {
                self.start_record(
                    ProgressKind::Terminated(succeeded),
                    self.evidence("CommandTermination", Some(succeeded)),
                );
                None
            }
            Effect::ServiceAccepted => {
                let outcome = ControlOutcome::ServiceAccepted {
                    response: Some(self.evidence("OperateAccepted", None)),
                };
                if self.phase == SendPhase::Operate && self.requires_release() {
                    self.start_release_pending(outcome);
                    None
                } else {
                    Some(outcome)
                }
            }
            Effect::ProtocolRejected => {
                let outcome = ControlOutcome::ProtocolRejected {
                    evidence: self.evidence("ServiceRejected", None),
                };
                if self.phase == SendPhase::Operate && self.requires_release() {
                    self.start_release_pending(outcome);
                    None
                } else {
                    Some(outcome)
                }
            }
            Effect::SelectionCancelled => {
                if self.retained_outcome.is_some() {
                    self.start_record(
                        ProgressKind::Released,
                        self.evidence("CancelAccepted", None),
                    );
                    None
                } else {
                    self.start_record(
                        ProgressKind::Cancelled,
                        self.evidence("CancelAccepted", None),
                    );
                    None
                }
            }
            Effect::Indeterminate => Some(ControlOutcome::Indeterminate {
                reason: "IEC control service evidence conflicted".into(),
                evidence: Some(self.evidence("Conflict", None)),
            }),
            Effect::CancelRejected => Some(ControlOutcome::Indeterminate {
                reason: "IEC Cancel service rejected the selection release request".into(),
                evidence: Some(self.evidence("CancelRejected", None)),
            }),
            Effect::Diagnostic
            | Effect::BufferedTermination
            | Effect::DuplicateTermination
            | Effect::UncorrelatedDiagnostic
            | Effect::Unchanged => None,
            Effect::LocalFailure => {
                return Err(config_error(
                    "IEC control stage failed before network submission",
                ));
            }
        })
    }

    fn evidence(&self, service: &str, succeeded: Option<bool>) -> Value {
        let mut evidence = json!({
            "protocol":"iec61850.mms",
            "service":service,
            "domain":self.point.object.domain(),
            "object":self.point.object.item(),
            "controlNumber":self.control_number,
            "selectionDiagnosis":self.operation.selection_diagnosis(),
            "operateDiagnosis":self.operation.operate_diagnosis(),
            "cancelDiagnosis":self.operation.cancel_diagnosis(),
            "succeeded":succeeded,
            "configEpoch":self.context.target().generation.config_epoch,
            "sessionEpoch":self.context.target().generation.session_epoch,
        });
        if service == "CancelAccepted" {
            evidence["cancelReason"] = json!(self.cancel_reason);
        }
        evidence
    }

    pub(crate) fn respond(&mut self, outcome: DriverResult<ControlOutcome>) {
        if let Some(reply) = self.reply.take() {
            if reply.send(outcome).is_err() {
                tracing::warn!(
                    point_id = self.point.id,
                    "IEC CO result arrived after caller ended"
                );
            }
        }
        if self.late_evidence.is_none() {
            drop(self.payload_quota.take());
            drop(self.count_quota.take());
        }
    }

    pub(crate) fn lost(&mut self, cause: DriverError) {
        let effect = self.operation.lost(self.bytes_may_have_left);
        let outcome = if effect == Effect::Indeterminate {
            Ok(unconfirmed(format_args!(
                "IEC CO service may have reached the peer: {cause}"
            )))
        } else {
            Err(cause)
        };
        self.respond(outcome);
    }
}

impl Drop for CoWork {
    fn drop(&mut self) {
        self.done.cancel();
        if self.reply.is_some() {
            self.lost(DriverError::ServiceUnavailable);
        }
    }
}

pub(crate) async fn next_progress(works: &mut [CoWork]) -> (usize, DriverResult<()>) {
    poll_fn(|cx| {
        for (index, work) in works.iter_mut().enumerate() {
            if let Some(progress) = work.progress.as_mut() {
                if let Poll::Ready(result) = progress.as_mut().poll(cx) {
                    return Poll::Ready((index, result));
                }
            }
        }
        Poll::Pending
    })
    .await
}

pub(crate) fn resolve_response(
    works: &mut Vec<CoWork>,
    ticket: Ticket,
    pdu: &Pdu<'_>,
) -> DriverResult<bool> {
    if let Some(index) = works.iter().position(|work| work.ticket == Some(ticket)) {
        if let Some(outcome) = works[index].response(pdu)? {
            works.remove(index).respond(Ok(outcome));
        }
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn route_report(
    works: &mut Vec<CoWork>,
    report: &ControlReport<'_>,
) -> DriverResult<()> {
    let mut matches = works
        .iter()
        .enumerate()
        .filter(|(_, work)| work.owns_report_identity(report));
    let Some((index, _)) = matches.next() else {
        return Err(DriverError::InvalidStateError(
            "IEC CO report has no owning control intent".into(),
        ));
    };
    if matches.next().is_some() {
        return Err(DriverError::InvalidStateError(
            "IEC CO report identity belongs to multiple intents".into(),
        ));
    }
    drop(matches);
    if let Some(outcome) = works[index].observe(report)? {
        works.remove(index).respond(Ok(outcome));
    }
    Ok(())
}
