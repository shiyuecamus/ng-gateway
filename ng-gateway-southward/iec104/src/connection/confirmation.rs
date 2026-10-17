//! Bounded association-owned confirmation and late durable completion.

use super::{
    application, state::ConnectionConfig, Connection, Error, OutboundI, Priority, Request,
    TransportWritten,
};
use ng_gateway_sdk::{
    control::{ControlContext, ControlOutcome, ControlSendPhase, ProtocolCompletion},
    error::{DriverError, DriverResult},
};
use ng_proto_iec104::{asdu::Asdu, frame::Apdu};
use ng_proto_iec104::{
    command::{Message, Request as CommandRequest, MAX_BYTES},
    confirmation::{Confirmation, Target, Transaction},
    frame::Sequence,
};
use serde_json::{json, Value};
use std::{fmt::Write, sync::Arc};
use tokio::sync::{oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Retained requests, confirmation snapshots and worker count share one reservation.
#[derive(Debug)]
pub(super) struct Budget {
    commands: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Budget {
    /// Invalid configuration creates no usable budget and never panics in Semaphore.
    pub(super) fn new(config: &ConnectionConfig) -> Option<Self> {
        if config.send_queue_capacity == 0
            || config.send_queue_capacity > u32::MAX as usize
            || config.max_pending_asdu_bytes == 0
            || config.max_pending_asdu_bytes > u32::MAX as usize
            || config.send_queue_capacity > Semaphore::MAX_PERMITS
            || config.max_pending_asdu_bytes > Semaphore::MAX_PERMITS
        {
            return None;
        }
        Some(Self {
            commands: Arc::new(Semaphore::new(config.send_queue_capacity)),
            bytes: Arc::new(Semaphore::new(config.max_pending_asdu_bytes)),
        })
    }

    /// Account fixed native retention as well as the actual three retained wire images.
    fn reserve(&self, commands: &[Asdu]) -> DriverResult<Reservation> {
        let bytes = commands
            .iter()
            .try_fold(0usize, |bytes, command| {
                bytes.checked_add(
                    std::mem::size_of::<application::Pending>()
                        + std::mem::size_of::<Asdu>()
                        + 3 * Apdu::information_wire_size(command),
                )
            })
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or_else(capacity)?;
        let count = u32::try_from(commands.len()).map_err(|_| capacity())?;
        if count == 0 {
            return Err(capacity());
        }
        let commands = Arc::clone(&self.commands)
            .try_acquire_many_owned(count)
            .map_err(|_| capacity())?;
        let bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(bytes)
            .map_err(|_| capacity())?;
        Ok(Reservation {
            _commands: commands,
            _bytes: bytes,
        })
    }
}

/// Reservations survive caller timeout and remain charged until the actual owner exits.
#[derive(Debug)]
struct Reservation {
    _commands: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

fn capacity() -> DriverError {
    DriverError::ResourceExhausted {
        resource: "IEC104 retained command count or byte budget exhausted".into(),
    }
}

/// One input batch is fully prepared before its durable phase grant.
pub(super) struct Batch {
    commands: Vec<Asdu>,
    context: ControlContext,
    reply: oneshot::Sender<DriverResult<ControlOutcome>>,
    request_cancel: CancellationToken,
    _reservation: Reservation,
}

impl std::fmt::Debug for Batch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Batch")
            .field("commands", &self.commands.len())
            .finish_non_exhaustive()
    }
}

/// Only a causally matching application response can change the latest snapshot.
#[derive(Clone, Debug)]
pub(super) struct Snapshot {
    request: [u8; MAX_BYTES],
    used: usize,
    written: Option<TransportWritten>,
    ordinal: u64,
    accepted: Option<(u8, u16, u16)>,
    terminal: Option<(Confirmation, u8, u16, u16)>,
}

impl Snapshot {
    fn new(asdu: &Asdu) -> DriverResult<Self> {
        let message =
            Message::try_from((asdu.identifier, asdu.raw.as_ref())).map_err(validation)?;
        Transaction::try_from(CommandRequest::try_from(message).map_err(validation)?)
            .map_err(validation)?;
        let mut request = [0; MAX_BYTES];
        let used = message.write(&mut request).map_err(validation)?;
        Ok(Self {
            request,
            used,
            written: None,
            ordinal: 0,
            accepted: None,
            terminal: None,
        })
    }

    fn evidence(&self, result: &str) -> Value {
        let mut request = String::with_capacity(2 * self.used);
        for byte in &self.request[..self.used] {
            let _ = write!(request, "{byte:02x}");
        }
        json!({"request":request,"result":result,
            "localSendSequence":self.written.map(|receipt|receipt.send_sequence), "transmissionOrdinal":self.ordinal.to_string(),
            "acceptance":self.accepted,"completion":self.terminal.map(|(_,cot,ns,nr)|(cot,ns,nr))})
    }
}

fn validation(error: impl std::fmt::Display) -> DriverError {
    DriverError::ValidationError(error.to_string())
}

/// A pending command is installed at its exact writer boundary before any reply can be read.
#[derive(Debug)]
pub(super) struct Pending {
    transaction: Transaction,
    snapshot: Snapshot,
    updates: watch::Sender<Snapshot>,
}

impl Pending {
    fn new(
        asdu: &Asdu,
        snapshot: Snapshot,
        updates: watch::Sender<Snapshot>,
    ) -> DriverResult<Self> {
        let message =
            Message::try_from((asdu.identifier, asdu.raw.as_ref())).map_err(validation)?;
        let transaction =
            Transaction::try_from(CommandRequest::try_from(message).map_err(validation)?)
                .map_err(validation)?;
        Ok(Self {
            transaction,
            snapshot,
            updates,
        })
    }

    pub(super) fn target(&self) -> Target {
        self.transaction.target()
    }

    /// Publish the real writer receipt; queue admission has no application meaning.
    pub(super) fn written(&mut self, receipt: TransportWritten, ordinal: u64) {
        self.snapshot.written = Some(receipt);
        self.snapshot.ordinal = ordinal;
        self.updates.send_replace(self.snapshot.clone());
    }
}

/// Return whether the response belonged to a control, ahead of lossy telemetry admission.
pub(super) fn receive(
    pending: &mut application::Owners,
    asdu: &Asdu,
    send: Sequence,
    receive: Sequence,
    acknowledged_count: u64,
) -> bool {
    let Ok(message) = Message::try_from((asdu.identifier, asdu.raw.as_ref())) else {
        return false;
    };
    let target = application::Target::Control(Target {
        common_address: asdu.identifier.common_address,
        address: message.object().address,
    });
    let Some(command) = pending.get_mut(&target) else {
        return false;
    };
    let application::Pending::Control(command) = command.as_mut() else {
        return false;
    };
    // The already validated peer N(R) must acknowledge this specific request.
    // Cumulative validated receipts remain unambiguous across any number of wraps.
    if command.snapshot.written.is_none() || acknowledged_count < command.snapshot.ordinal {
        return false;
    }
    let Some(confirmation) = command.transaction.receive(asdu.identifier, &asdu.raw) else {
        return false;
    };
    let cot = u8::from(asdu.identifier.transmission);
    match confirmation {
        Confirmation::Accepted => {
            command.snapshot.accepted = Some((cot, send.into(), receive.into()))
        }
        _ => command.snapshot.terminal = Some((confirmation, cot, send.into(), receive.into())),
    }
    command.updates.send_replace(command.snapshot.clone());
    if !matches!(confirmation, Confirmation::Accepted) {
        pending.remove(&target);
    }
    true
}

impl Connection {
    /// Execute a bounded batch once; the session retains late confirmation ownership.
    pub async fn execute_control(
        &self,
        commands: Vec<Asdu>,
        context: ControlContext,
        phase: ControlSendPhase,
    ) -> DriverResult<ControlOutcome> {
        let reservation = self
            .control_budget
            .as_ref()
            .ok_or_else(capacity)?
            .reserve(&commands)?;
        let request_cancel = context.cancellation().child_token();
        let _caller = request_cancel.clone().drop_guard();
        // Retain only the admitted payload and exact Vec count, never a large
        // caller allocation behind a small Bytes view or excess Vec capacity.
        let mut retained = Vec::with_capacity(commands.len());
        for mut command in commands {
            Snapshot::new(&command)?;
            command.raw = bytes::Bytes::copy_from_slice(&command.raw);
            retained.push(command);
        }
        let commands = retained;
        if !context.target().binding.requires_termination
            || context.target().binding.requires_release
            || !matches!(
                phase,
                ControlSendPhase::Action
                    | ControlSendPhase::ParameterWrite
                    | ControlSendPhase::Operate
            )
        {
            return Err(validation(
                "IEC104 execute requires an immediate termination-bearing control binding",
            ));
        }
        let mut worst = Vec::with_capacity(commands.len());
        for command in &commands {
            let mut snapshot = Snapshot::new(command)?;
            snapshot.written = Some(TransportWritten {
                send_sequence: 32767,
                wire_bytes: 255,
            });
            snapshot.ordinal = u64::MAX;
            snapshot.accepted = Some((255, 32767, 32767));
            snapshot.terminal = Some((Confirmation::Terminated, 255, 32767, 32767));
            let mut item = snapshot.evidence("invalidTerminalEvidence");
            if worst.is_empty() {
                // Every retained error character may require a six-byte JSON escape.
                item["nativeError"] = Value::String("\u{0}".repeat(256));
            }
            worst.push(item);
        }
        let mut evidence = batch_evidence(&context, worst);
        evidence["grantError"] = Value::String("\u{0}".repeat(256));
        context.validate_completion_evidence(json!({"driverCompletion": {
            "kind":"partialProtocolCompletion","evidence":evidence,"response":null,
            "reason":"IEC104 native confirmation owner completed with retained evidence; this upper bound includes every possible fixed result reason"
        }})).await?;
        if !self.is_active().await {
            return Err(DriverError::ServiceUnavailable);
        }
        let sender = self
            .sender
            .load_full()
            .ok_or(DriverError::ServiceUnavailable)?;
        if let Err(error) = context.before_send(phase).await {
            return Ok(ControlOutcome::NotSent {
                reason: "Host dispatch grant failed before native batch admission".into(),
                evidence: json!({"protocol":"iec104","sent":0,
                    "grantError":error.to_string().chars().take(256).collect::<String>()}),
            });
        }
        let (reply, receiver) = oneshot::channel();
        let batch = Batch {
            commands,
            context: context.clone(),
            reply,
            request_cancel,
            _reservation: reservation,
        };
        tokio::select! {
            biased;
            _ = context.cancellation().cancelled() => return Ok(not_sent("Cancelled before native admission")),
            _ = tokio::time::sleep_until(context.deadline().into()) => return Ok(not_sent("Expired before native admission")),
            result = sender.send(Request::Batch(Box::new(batch))) => {
                if result.is_err() { return Ok(not_sent("Association closed before native admission")); }
            }
        }
        receiver.await.map_err(|_| {
            DriverError::ExecutionError(
                "IEC104 control owner exited without a completion report".into(),
            )
        })?
    }
}

fn not_sent(reason: &str) -> ControlOutcome {
    ControlOutcome::NotSent {
        reason: reason.into(),
        evidence: json!({"protocol":"iec104","sent":0,"reason":reason}),
    }
}

impl Batch {
    /// A batch still in its native admission queue has performed no transport write.
    pub(super) fn reject(self) {
        let _ = self
            .reply
            .send(Ok(not_sent("Native owner stopped before batch dispatch")));
    }
    /// The transport JoinSet owns this task, including all post-deadline evidence work.
    pub(super) async fn run(
        self,
        session: Arc<Connection>,
        stop: CancellationToken,
    ) -> DriverResult<()> {
        let Self {
            commands,
            context,
            reply,
            request_cancel,
            _reservation,
        } = self;
        let mut reply = Some(reply);
        let mut results = Vec::with_capacity(commands.len());
        let mut succeeded = 0;
        let mut rejected = 0;
        let mut unknown = false;
        let mut interrupted = false;
        for command in &commands {
            if interrupted
                || stop.is_cancelled()
                || request_cancel.is_cancelled()
                || context.remaining().is_err()
            {
                interrupted = true;
                results.push(Snapshot::new(command)?.evidence("notSent"));
                continue;
            }
            let snapshot = Snapshot::new(command)?;
            let (updates, mut observed) = watch::channel(snapshot.clone());
            let pending = Pending::new(command, snapshot, updates)?;
            let mut request =
                OutboundI::new(command.clone(), Priority::High).map_err(validation)?;
            request.application = Some(Box::new(application::Pending::Control(pending)));
            let written = session
                .submit_control(request, context.deadline(), request_cancel.clone())
                .await;
            if let Err(error) = written {
                let unsent = matches!(
                    error,
                    Error::ErrSendRequestTimeout
                        | Error::ErrSendRequestCancelled
                        | Error::ErrControlQueueFull
                        | Error::ErrApplicationTargetBusy
                        | Error::ErrControlNotSent
                        | Error::ErrNotActive
                );
                unknown |= !unsent;
                let mut evidence =
                    observed
                        .borrow()
                        .evidence(if unsent { "notSent" } else { "indeterminate" });
                evidence["nativeError"] =
                    Value::String(error.to_string().chars().take(256).collect());
                results.push(evidence);
                interrupted = true;
                continue;
            }
            let mut acceptance_recorded = false;
            loop {
                let snapshot = observed.borrow_and_update().clone();
                if let Some((termination, ..)) = snapshot.terminal {
                    match termination {
                        Confirmation::Terminated => {
                            succeeded += 1;
                            results.push(snapshot.evidence("protocolSucceeded"));
                        }
                        Confirmation::Rejected(_) => {
                            rejected += 1;
                            results.push(snapshot.evidence("protocolRejected"));
                            interrupted = true;
                        }
                        Confirmation::Accepted => {
                            unknown = true;
                            interrupted = true;
                            results.push(snapshot.evidence("invalidTerminalEvidence"));
                        }
                    }
                    break;
                }
                if snapshot.accepted.is_some()
                    && !acceptance_recorded
                    && !interrupted
                    && context.remaining().is_ok()
                {
                    context
                        .awaiting_termination(snapshot.evidence("serviceAccepted"))
                        .await?;
                    acceptance_recorded = true;
                }
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        unknown = true; interrupted = true;
                        results.push(snapshot.evidence("indeterminate")); break;
                    }
                    changed = observed.changed() => {
                        if changed.is_err() { unknown = true; interrupted = true; results.push(snapshot.evidence("indeterminate")); break; }
                    }
                    _ = request_cancel.cancelled(), if !interrupted => {
                        interrupted = true;
                        if let Some(reply) = reply.take() { let _ = reply.send(Ok(ControlOutcome::Indeterminate {
                            reason:"IEC104 confirmation wait cancelled after transport write".into(),
                            evidence:Some(json!({"completed":results,"pending":snapshot.evidence("indeterminate")})),
                        })); }
                    }
                    _ = tokio::time::sleep_until(context.deadline().into()), if !interrupted => {
                        interrupted = true;
                        if let Some(reply) = reply.take() { let _ = reply.send(Ok(ControlOutcome::Indeterminate {
                            reason:"IEC104 confirmation deadline reached after transport write".into(),
                            evidence:Some(json!({"completed":results,"pending":snapshot.evidence("indeterminate")})),
                        })); }
                    }
                }
            }
        }
        let evidence = batch_evidence(&context, results);
        let outcome = if unknown {
            ControlOutcome::Indeterminate {
                reason: "IEC104 association ended with unconfirmed effects".into(),
                evidence: Some(evidence),
            }
        } else if succeeded == commands.len() {
            context
                .terminated(ProtocolCompletion::Succeeded, evidence.clone())
                .await?;
            ControlOutcome::ProtocolSucceeded {
                evidence,
                response: None,
            }
        } else if succeeded > 0 {
            context
                .terminated(ProtocolCompletion::Partial, evidence.clone())
                .await?;
            ControlOutcome::PartialProtocolCompletion { evidence }
        } else if rejected > 0 {
            context
                .terminated(ProtocolCompletion::Rejected, evidence.clone())
                .await?;
            ControlOutcome::ProtocolRejected { evidence }
        } else {
            ControlOutcome::NotSent {
                reason: "IEC104 native owner proved zero transport writes".into(),
                evidence,
            }
        };
        if let Some(reply) = reply {
            let _ = reply.send(Ok(outcome));
        }
        drop(_reservation);
        Ok(())
    }
}

/// Epochs and the original operation identify the owner; no reconnect can inherit it.
fn batch_evidence(context: &ControlContext, commands: Vec<Value>) -> Value {
    json!({"protocol":"iec104","operationId":context.identity().operation_id,
        "configEpoch":context.target().generation.config_epoch.to_string(),
        "sessionEpoch":context.target().generation.session_epoch.to_string(),"commands":commands})
}
