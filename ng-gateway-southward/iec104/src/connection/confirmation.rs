//! Bounded association-owned confirmation and late durable completion.

use super::{
    state::ConnectionConfig, Connection, Error, OutboundI, Priority, Request, TransportWritten,
};
use crate::connection::application::{
    Owners, Pending as ApplicationPending, Target as ApplicationTarget,
};
use bytes::Bytes;
use ng_gateway_models::{control::phase::ControlSendPhase, value::text::BoundedText};
use ng_gateway_sdk::{
    control::{ControlContext, ControlOutcome, ProtocolCompletion},
    error::{DriverError, DriverResult},
};
use ng_proto_iec104::{
    asdu::Asdu,
    command::{Message, Request as CommandRequest, MAX_BYTES},
    confirmation::{Confirmation, Operation, Target, Transaction},
    frame::{Apdu, Sequence, MIN_INFORMATION_BYTES},
};
use oneshot::Sender;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fmt::{Debug, Display, Formatter, Result as FmtResult, Write},
    mem,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{oneshot, watch, OwnedSemaphorePermit, Semaphore},
    time,
};
use tokio_util::sync::CancellationToken;
use watch::Sender as WatchSender;

/// Retained requests, confirmation snapshots and worker count share one reservation.
#[derive(Debug)]
pub(super) struct Budget {
    commands: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    targets: Arc<Mutex<HashSet<Target>>>,
}

impl Budget {
    /// Invalid configuration creates no usable budget and never panics in Semaphore.
    pub(super) fn new(config: &ConnectionConfig) -> Option<Self> {
        if config.send_queue_capacity == 0
            || config.send_queue_capacity > ConnectionConfig::MAX_CONTROL_CAPACITY
            || config.max_pending_asdu_bytes < MIN_INFORMATION_BYTES
            || config.max_pending_asdu_bytes > ConnectionConfig::MAX_CONTROL_CAPACITY
        {
            return None;
        }
        Some(Self {
            commands: Arc::new(Semaphore::new(config.send_queue_capacity)),
            bytes: Arc::new(Semaphore::new(config.max_pending_asdu_bytes)),
            targets: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Account fixed native retention as well as the actual three retained wire images.
    fn reserve(&self, commands: &[Asdu]) -> DriverResult<Option<Reservation>> {
        let bytes = commands
            .iter()
            .try_fold(0usize, |bytes, command| {
                bytes.checked_add(
                    3 * (mem::size_of::<ApplicationPending>()
                        + mem::size_of::<Asdu>()
                        + 3 * Apdu::information_wire_size(command))
                        + 4 * mem::size_of::<Target>(),
                )
            })
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or_else(capacity)?;
        let count = u32::try_from(commands.len()).map_err(|_| capacity())?;
        if count == 0 {
            return Err(capacity());
        }
        let command_permit = Arc::clone(&self.commands)
            .try_acquire_many_owned(count)
            .map_err(|_| capacity())?;
        let bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(bytes)
            .map_err(|_| capacity())?;
        let mut owned_targets = HashSet::with_capacity(commands.len());
        let mut selects = false;
        for command in commands {
            let message = Message::try_from((command.identifier, command.raw.as_ref()))
                .map_err(validation)?;
            let request = CommandRequest::try_from(message).map_err(validation)?;
            selects |= Operation::try_from(request).map_err(validation)? == Operation::Select;
            let transaction = Transaction::try_from(request).map_err(validation)?;
            owned_targets.insert(transaction.target());
        }
        if selects && owned_targets.len() != commands.len() {
            return Err(validation(
                "IEC104 SBO batch cannot select or execute an aliased target twice",
            ));
        }
        let mut targets = self.targets.lock().map_err(|_| capacity())?;
        if !targets.is_disjoint(&owned_targets) {
            return Ok(None);
        }
        targets.extend(owned_targets.iter().copied());
        Ok(Some(Reservation {
            _commands: command_permit,
            _bytes: bytes,
            targets: Arc::clone(&self.targets),
            owned_targets,
        }))
    }
}

/// Reservations survive caller timeout and remain charged until the actual owner exits.
#[derive(Debug)]
struct Reservation {
    _commands: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
    targets: Arc<Mutex<HashSet<Target>>>,
    owned_targets: HashSet<Target>,
}

impl Drop for Reservation {
    /// Keep native target exclusion through every phase and every late owner wait.
    fn drop(&mut self) {
        match self.targets.lock() {
            Ok(mut targets) => {
                for target in &self.owned_targets {
                    targets.remove(target);
                }
            }
            Err(_) => {
                tracing::error!("IEC104 native target registry poisoned; admission remains closed")
            }
        }
    }
}

impl Reservation {
    /// Definitive native retirement precedes durable terminal publication; data stays charged.
    fn release_targets(&mut self) -> DriverResult<()> {
        let mut targets = self.targets.lock().map_err(|_| capacity())?;
        for target in self.owned_targets.drain() {
            targets.remove(&target);
        }
        Ok(())
    }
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
    reply: Sender<DriverResult<ControlOutcome>>,
    request_cancel: CancellationToken,
    _reservation: Reservation,
    select_before_operate: bool,
}

impl Debug for Batch {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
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
        let request = CommandRequest::try_from(message).map_err(validation)?;
        Transaction::try_from(request).map_err(validation)?;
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

fn validation(error: impl Display) -> DriverError {
    DriverError::ValidationError(error.to_string())
}

/// Borrowed native facts cross this adapter with their original validation error.
fn native_request(asdu: &Asdu) -> DriverResult<CommandRequest> {
    CommandRequest::try_from(
        Message::try_from((asdu.identifier, asdu.raw.as_ref())).map_err(validation)?,
    )
    .map_err(validation)
}

/// The kernel owns SE/COT conversion; every phase retains the original value and timestamp.
fn phase_command(command: &Asdu, phase: Operation) -> DriverResult<Asdu> {
    let request =
        CommandRequest::try_from((native_request(command)?, phase)).map_err(validation)?;
    Asdu::try_from(request).map_err(validation)
}

/// Error projection has a fixed retained bound and stays in the original receiving domain.
fn diagnostic(context: &ControlContext, error: impl Display) -> DriverResult<String> {
    let prefix = BoundedText::<1024>::prefix(format_args!("{error}"), 256)
        .map_err(|_| DriverError::DataAdmission)?;
    let prefix = <&str>::try_from(&prefix).map_err(|_| DriverError::DataAdmission)?;
    context
        .receiving()
        .format(format_args!("{prefix}"))
        .map_err(|_| DriverError::DataAdmission)
}

/// A pending command is installed at its exact writer boundary before any reply can be read.
#[derive(Debug)]
pub(super) struct Pending {
    transaction: Transaction,
    snapshot: Snapshot,
    updates: WatchSender<Snapshot>,
}

impl Pending {
    fn new(asdu: &Asdu, snapshot: Snapshot, updates: WatchSender<Snapshot>) -> DriverResult<Self> {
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
    pending: &mut Owners,
    asdu: &Asdu,
    send: Sequence,
    receive: Sequence,
    acknowledged_count: u64,
) -> bool {
    let Ok(message) = Message::try_from((asdu.identifier, asdu.raw.as_ref())) else {
        return false;
    };
    let target = ApplicationTarget::Control(Target {
        common_address: asdu.identifier.common_address,
        address: message.object().address,
    });
    let Some(command) = pending.get_mut(&target) else {
        return false;
    };
    let ApplicationPending::Control(command) = command.as_mut() else {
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
        let Some(reservation) = self
            .control_budget
            .as_ref()
            .ok_or_else(capacity)?
            .reserve(&commands)?
        else {
            return Ok(not_sent("IEC104 native control target is already owned"));
        };
        let request_cancel = context.cancellation().child_token();
        let _caller = request_cancel.clone().drop_guard();
        // Retain only the admitted payload and exact Vec count, never a large
        // caller allocation behind a small Bytes view or excess Vec capacity.
        let mut retained = Vec::with_capacity(commands.len());
        let mut select_before_operate = false;
        for mut command in commands {
            let operation = Operation::try_from(native_request(&command)?).map_err(validation)?;
            if operation == Operation::Cancel {
                return Err(validation(
                    "IEC104 a new control intent cannot begin with Cancel",
                ));
            }
            select_before_operate |= operation == Operation::Select;
            Snapshot::new(&command)?;
            command.raw = Bytes::copy_from_slice(&command.raw);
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
        for (index, command) in commands.iter().enumerate() {
            let phases: &[Operation] = if Operation::try_from(native_request(command)?)
                .map_err(validation)?
                == Operation::Select
            {
                &[Operation::Select, Operation::Execute, Operation::Cancel]
            } else {
                &[Operation::Execute]
            };
            for &operation in phases {
                let mut snapshot = Snapshot::new(&phase_command(command, operation)?)?;
                snapshot.written = Some(TransportWritten {
                    send_sequence: 32767,
                    wire_bytes: 255,
                });
                snapshot.ordinal = u64::MAX;
                snapshot.accepted = Some((255, 32767, 32767));
                snapshot.terminal = Some((Confirmation::Terminated, 255, 32767, 32767));
                let mut item = snapshot.evidence("invalidTerminalEvidence");
                item["phase"] = Value::from(<&str>::from(operation));
                item["commandIndex"] = Value::from(index);
                // Each phase error may contain six-byte JSON escapes.
                item["nativeError"] = Value::String("\u{0}".repeat(256));
                worst.push(item);
            }
        }
        let mut evidence = batch_evidence(&context, worst);
        evidence["heldSelections"] = Value::from((0..commands.len()).collect::<Vec<_>>());
        evidence["pending"] = evidence["commands"]
            .as_array()
            .and_then(|rows| rows.first())
            .cloned()
            .unwrap_or(Value::Null);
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
        if let Err(error) = context
            .before_send(if select_before_operate {
                ControlSendPhase::Select
            } else {
                phase
            })
            .await
        {
            let diagnostic = diagnostic(&context, error)?;
            let mut evidence = json!({"protocol":"iec104","sent":0});
            // Move the exact-capacity received text instead of json!'s extra String clone.
            evidence["grantError"] = Value::String(diagnostic);
            return Ok(ControlOutcome::NotSent {
                reason: "Host dispatch grant failed before native batch admission".into(),
                evidence,
            });
        }
        let (reply, receiver) = oneshot::channel();
        let batch = Batch {
            commands,
            context: context.clone(),
            reply,
            request_cancel,
            _reservation: reservation,
            select_before_operate,
        };
        tokio::select! {
            biased;
            _ = context.cancellation().cancelled() => return Ok(not_sent("Cancelled before native admission")),
            _ = time::sleep_until(context.deadline().into()) => return Ok(not_sent("Expired before native admission")),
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

/// A definite phase result never erases a still-held selection or another unknown effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    NotSent,
    Unknown,
    Selected,
    Cancelled,
    Executed,
    Rejected,
}

/// One association-owned task retains all phase facts and reservations until real retirement.
struct Runner {
    session: Arc<Connection>,
    stop: CancellationToken,
    context: ControlContext,
    reply: Option<Sender<DriverResult<ControlOutcome>>>,
    request_cancel: CancellationToken,
    results: Vec<Value>,
    selected: Vec<bool>,
    select_before_operate: bool,
    interrupted: bool,
    grant_error: Option<String>,
    _reservation: Reservation,
}

impl Batch {
    /// A queued batch has not reached any transport writer.
    pub(super) fn reject(self) {
        let _ = self
            .reply
            .send(Ok(not_sent("Native owner stopped before batch dispatch")));
    }

    /// Every phase and post-deadline wait belongs to this existing transport JoinSet.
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
            select_before_operate,
        } = self;
        let mut runner = Runner {
            session,
            stop,
            context,
            reply: Some(reply),
            request_cancel,
            results: Vec::with_capacity(commands.len() * 3),
            selected: vec![false; commands.len()],
            select_before_operate,
            interrupted: false,
            grant_error: None,
            _reservation,
        };
        let outcome = runner.run_commands(&commands).await?;
        if !runner.selected.iter().any(|selected| *selected) {
            runner._reservation.release_targets()?;
        }
        if let Some(reply) = runner.reply.take() {
            let _ = reply.send(Ok(outcome));
        }
        // A verified Select or rejected/lost Execute/Cancel can leave remote ownership.
        // Keep native exclusion and its data charged until this exact association retires.
        if runner.selected.iter().any(|selected| *selected) && !runner.stop.is_cancelled() {
            runner.stop.cancelled().await;
        }
        Ok(())
    }
}

impl Runner {
    /// No execution phase has reached the writer when selection aborts or is cancelled.
    fn record_unsent_execution(&mut self, commands: &[Asdu]) -> DriverResult<()> {
        for (index, command) in commands.iter().enumerate() {
            self.record(
                &Snapshot::new(&phase_command(command, Operation::Execute)?)?,
                "notSent",
                Operation::Execute,
                index,
            );
        }
        Ok(())
    }
    /// Evidence always carries the original operation and association generation.
    fn evidence(&self) -> Value {
        let mut evidence = batch_evidence(&self.context, self.results.clone());
        evidence["heldSelections"] = Value::from(
            self.selected
                .iter()
                .enumerate()
                .filter_map(|(index, selected)| selected.then_some(index))
                .collect::<Vec<_>>(),
        );
        if let Some(error) = &self.grant_error {
            evidence["grantError"] = Value::String(error.clone());
        }
        evidence
    }

    /// A retained remote selection is an unresolved outcome, even with known executed items.
    fn unknown(&self, reason: &str) -> ControlOutcome {
        ControlOutcome::Indeterminate {
            reason: reason.into(),
            evidence: Some(self.evidence()),
        }
    }

    /// Retain complete phase identity without inferring execution from selection or APCI ACK.
    fn record(&mut self, snapshot: &Snapshot, result: &str, operation: Operation, index: usize) {
        let mut evidence = snapshot.evidence(result);
        evidence["phase"] = Value::from(<&str>::from(operation));
        evidence["commandIndex"] = Value::from(index);
        self.results.push(evidence);
    }

    /// The native writer and correlated watch are shared by Direct, Select, Execute and Cancel.
    async fn exchange(
        &mut self,
        command: &Asdu,
        operation: Operation,
        index: usize,
    ) -> DriverResult<Effect> {
        let command = phase_command(command, operation)?;
        let snapshot = Snapshot::new(&command)?;
        if self.interrupted
            || self.stop.is_cancelled()
            || self.request_cancel.is_cancelled()
            || self.context.remaining().is_err()
        {
            self.interrupted = true;
            self.record(&snapshot, "notSent", operation, index);
            return Ok(Effect::NotSent);
        }
        let (updates, mut observed) = watch::channel(snapshot.clone());
        let pending = Pending::new(&command, snapshot, updates)?;
        let mut request = OutboundI::new(command, Priority::High).map_err(validation)?;
        request.application = Some(Box::new(ApplicationPending::Control(pending)));
        if let Err(error) = self
            .session
            .submit_control(
                request,
                self.context.deadline(),
                self.request_cancel.child_token().into(),
            )
            .await
        {
            let unsent = matches!(
                error,
                Error::ErrSendRequestTimeout
                    | Error::ErrSendRequestCancelled
                    | Error::ErrControlQueueFull
                    | Error::ErrApplicationTargetBusy
                    | Error::ErrControlNotSent
                    | Error::ErrNotActive
            );
            let snapshot = observed.borrow().clone();
            self.record(
                &snapshot,
                if unsent { "notSent" } else { "indeterminate" },
                operation,
                index,
            );
            if let Some(last) = self.results.last_mut() {
                last["nativeError"] = Value::String(diagnostic(&self.context, error)?);
            }
            self.interrupted |= !unsent || self.context.remaining().is_err();
            return Ok(if unsent {
                Effect::NotSent
            } else {
                Effect::Unknown
            });
        }
        let mut acceptance_recorded = false;
        loop {
            let snapshot = observed.borrow_and_update().clone();
            if let Some((confirmation, ..)) = snapshot.terminal {
                let (effect, result) = match confirmation {
                    Confirmation::Selected => (Effect::Selected, "selected"),
                    Confirmation::Cancelled => (Effect::Cancelled, "selectionCancelled"),
                    Confirmation::Terminated => (Effect::Executed, "protocolSucceeded"),
                    Confirmation::Rejected(_) => (Effect::Rejected, "protocolRejected"),
                    Confirmation::Accepted => (Effect::Unknown, "invalidTerminalEvidence"),
                };
                self.record(&snapshot, result, operation, index);
                return Ok(effect);
            }
            if operation == Operation::Execute
                && snapshot.accepted.is_some()
                && !acceptance_recorded
                && !self.interrupted
                && self.context.remaining().is_ok()
            {
                self.context
                    .awaiting_termination(snapshot.evidence("serviceAccepted"))
                    .await?;
                acceptance_recorded = true;
            }
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => {
                    self.interrupted = true;
                    self.record(&snapshot, "indeterminate", operation, index);
                    return Ok(Effect::Unknown);
                }
                changed = observed.changed() => {
                    if changed.is_err() {
                        self.interrupted = true;
                        self.record(&snapshot, "indeterminate", operation, index);
                        return Ok(Effect::Unknown);
                    }
                }
                _ = self.request_cancel.cancelled(), if !self.interrupted => {
                    self.interrupted = true;
                    self.reply_interrupted(&snapshot, "IEC104 confirmation wait cancelled after transport write");
                }
                _ = time::sleep_until(self.context.deadline().into()), if !self.interrupted => {
                    self.interrupted = true;
                    self.reply_interrupted(&snapshot, "IEC104 confirmation deadline reached after transport write");
                }
            }
        }
    }

    /// Caller completion cannot block HTTP/control drain before the association can retire.
    /// The existing native JoinSet retains data, target exclusion and late progress callbacks.
    fn reply_interrupted(&mut self, pending: &Snapshot, reason: &str) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Ok(ControlOutcome::Indeterminate {
                reason: reason.into(),
                evidence: Some(
                    json!({"completed":self.results,"pending":pending.evidence("indeterminate")}),
                ),
            }));
        }
    }

    /// A single durable Select grant covers all prevalidated selections in this batch.
    /// No Execute is written until their positive replies and a new Operate grant.
    async fn run_commands(&mut self, commands: &[Asdu]) -> DriverResult<ControlOutcome> {
        if self.select_before_operate {
            let mut selection_failed = false;
            let mut selection_rejected = false;
            let mut selection_unknown = false;
            for (index, command) in commands.iter().enumerate() {
                if Operation::try_from(native_request(command)?).map_err(validation)?
                    != Operation::Select
                {
                    continue;
                }
                let effect = if selection_failed {
                    self.record(
                        &Snapshot::new(command)?,
                        "notSent",
                        Operation::Select,
                        index,
                    );
                    Effect::NotSent
                } else {
                    self.exchange(command, Operation::Select, index).await?
                };
                match effect {
                    Effect::Selected => self.selected[index] = true,
                    Effect::Rejected => {
                        selection_failed = true;
                        selection_rejected = true;
                    }
                    Effect::NotSent => selection_failed = true,
                    _ => {
                        selection_failed = true;
                        selection_unknown = true;
                    }
                }
            }
            if selection_unknown {
                self.record_unsent_execution(commands)?;
                return Ok(self.unknown("IEC104 selection has unconfirmed effects"));
            }
            if !self.selected.iter().any(|selected| *selected) {
                self.record_unsent_execution(commands)?;
                if selection_rejected {
                    self._reservation.release_targets()?;
                    self.context
                        .terminated(ProtocolCompletion::Rejected, self.evidence())
                        .await?;
                }
                return Ok(if selection_rejected {
                    ControlOutcome::ProtocolRejected {
                        evidence: self.evidence(),
                    }
                } else {
                    ControlOutcome::NotSent {
                        reason: "IEC104 native owner proved zero selection writes".into(),
                        evidence: self.evidence(),
                    }
                });
            }
            if self.interrupted || self.context.remaining().is_err() {
                self.record_unsent_execution(commands)?;
                // Preserve a verified late Select without reopening Operate or Cancel.
                self.context.selected(self.evidence()).await?;
                return Ok(self.unknown("IEC104 selection confirmed after sending authority ended"));
            }
            self.context.selected(self.evidence()).await?;
            if selection_failed {
                return self.cancel_selections(commands).await;
            }
            if let Err(error) = self.context.before_send(ControlSendPhase::Operate).await {
                self.grant_error = Some(diagnostic(&self.context, error)?);
                return self.cancel_selections(commands).await;
            }
        }
        let mut succeeded = 0;
        let mut rejected = 0;
        let mut unknown = false;
        let mut halted = false;
        for (index, command) in commands.iter().enumerate() {
            let effect = if halted {
                self.record(
                    &Snapshot::new(&phase_command(command, Operation::Execute)?)?,
                    "notSent",
                    Operation::Execute,
                    index,
                );
                Effect::NotSent
            } else {
                self.exchange(command, Operation::Execute, index).await?
            };
            match effect {
                Effect::Executed => {
                    succeeded += 1;
                    self.selected[index] = false;
                }
                Effect::Rejected => {
                    rejected += 1;
                    halted = true;
                }
                Effect::NotSent => halted = true,
                _ => {
                    unknown = true;
                    halted = true;
                }
            }
        }
        if unknown || self.selected.iter().any(|selected| *selected) {
            return Ok(
                self.unknown("IEC104 command effects or remote selections remain unresolved")
            );
        }
        let evidence = self.evidence();
        self._reservation.release_targets()?;
        if succeeded == commands.len() {
            self.context
                .terminated(ProtocolCompletion::Succeeded, evidence.clone())
                .await?;
            Ok(ControlOutcome::ProtocolSucceeded {
                evidence,
                response: None,
            })
        } else if succeeded > 0 {
            self.context
                .terminated(ProtocolCompletion::Partial, evidence.clone())
                .await?;
            Ok(ControlOutcome::PartialProtocolCompletion { evidence })
        } else if rejected > 0 {
            self.context
                .terminated(ProtocolCompletion::Rejected, evidence.clone())
                .await?;
            Ok(ControlOutcome::ProtocolRejected { evidence })
        } else {
            Ok(ControlOutcome::NotSent {
                reason: "IEC104 native owner proved zero transport writes".into(),
                evidence,
            })
        }
    }

    /// Only an unconsumed selection and a fresh Cancel grant permit deactivation.
    /// A negative/lost response never releases the operation's physical occupancy.
    async fn cancel_selections(&mut self, commands: &[Asdu]) -> DriverResult<ControlOutcome> {
        self.record_unsent_execution(commands)?;
        if self.interrupted || self.context.remaining().is_err() {
            return Ok(self.unknown("IEC104 selection remains held after sending authority ended"));
        }
        if let Err(error) = self.context.before_send(ControlSendPhase::Cancel).await {
            self.grant_error = Some(diagnostic(&self.context, error)?);
            return Ok(self.unknown("IEC104 selection Cancel was not authorized"));
        }
        for (index, command) in commands.iter().enumerate() {
            if self.selected[index]
                && self.exchange(command, Operation::Cancel, index).await? == Effect::Cancelled
            {
                self.selected[index] = false;
            }
        }
        if self.selected.iter().any(|selected| *selected) {
            return Ok(self.unknown("IEC104 selection Cancel did not confirm every release"));
        }
        let evidence = self.evidence();
        self._reservation.release_targets()?;
        self.context.selection_cancelled(evidence.clone()).await?;
        Ok(ControlOutcome::SelectionCancelled { evidence })
    }
}

/// Epochs and the original operation identify the owner; no reconnect can inherit it.
fn batch_evidence(context: &ControlContext, commands: Vec<Value>) -> Value {
    json!({"protocol":"iec104","operationId":context.identity().operation_id,
        "configEpoch":context.target().generation.config_epoch.to_string(),
        "sessionEpoch":context.target().generation.session_epoch.to_string(),"commands":commands})
}

#[cfg(test)]
mod capacity_configuration_tests {
    use super::{Budget, ConnectionConfig};
    use crate::{
        connection::{interrogation::Budget as InterrogationBudget, state::SessionState},
        types::Iec104ChannelConfig,
    };
    use ng_proto_iec104::frame::MIN_INFORMATION_BYTES;
    use std::{error::Error as StdError, time::Instant};

    /// Configuration must match the complete APCI/link and control/read reservation constructors.
    /// The smallest valid wire envelope still permits a separate application quota refusal.
    #[test]
    fn configuration_and_native_capacity_admission_are_identical() -> Result<(), Box<dyn StdError>>
    {
        let maximum = ConnectionConfig::MAX_CONTROL_CAPACITY;
        for (count, bytes, expected) in [
            (0, 1024, false),
            (1024, 0, false),
            (1, 1, false),
            (1, MIN_INFORMATION_BYTES - 1, false),
            (1, MIN_INFORMATION_BYTES, true),
            (maximum, maximum, true),
            (maximum + 1, MIN_INFORMATION_BYTES, false),
            (1, maximum + 1, false),
            (usize::MAX, 1024, false),
            (1024, usize::MAX, false),
        ] {
            let channel: Iec104ChannelConfig = serde_json::from_value(serde_json::json!({
                "host":"127.0.0.1","interrogationParallelism":1,
                "sendQueueCapacity":count,"maxPendingAsduBytes":bytes
            }))?;
            let native = ConnectionConfig {
                send_queue_capacity: count,
                max_pending_asdu_bytes: bytes,
                ..ConnectionConfig::default()
            };
            assert_eq!(
                channel.validate().is_ok(),
                expected,
                "config {count}/{bytes}"
            );
            let accepted = SessionState::new(&native, Instant::now()).is_ok()
                && Budget::new(&native).is_some()
                && InterrogationBudget::new(&native).is_some();
            assert_eq!(accepted, expected, "complete native {count}/{bytes}");
        }
        Ok(())
    }
}
