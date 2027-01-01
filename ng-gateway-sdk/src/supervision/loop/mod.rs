//! Unified supervision loop implementation.
//!
//! This module provides a reusable lifecycle controller that:
//! - publishes `watch<Arc<ConnectionState>>` snapshots
//! - publishes/clears the data-plane handle via `HandleCell`
//! - enforces retry budget/backoff via `RetryController`
//! - supports best-effort reconnect requests (control plane)

use super::{
    handle::HandleCell,
    observer::{NoopObserver, Observer},
    protocol::{Connector, ReconnectHandle, RunOutcome, Session, SessionContext},
    state::{
        ConnectionState, FailureKind, FailurePhase, FailureReport, Phase, RetryBudgetSnapshot,
    },
};
use crate::{
    capability::{Context, Reply},
    error::{DriverResult, NorthwardResult},
    ingress::{IngressGeneration, SampleIngress},
    retry::{RetryController, RetryDecision, RetryPolicy},
};
use bytes::Bytes;
use ng_gateway_models::generation::SessionGeneration;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch, Mutex},
    task::{JoinError, JoinHandle},
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{info_span, Instrument, Span};
use watch::{Receiver, Sender};

#[cfg(test)]
#[path = "../../../tests/unit/supervision/loop.rs"]
mod tests;

/// Configuration for a supervised component loop.
#[derive(Clone)]
pub struct SupervisorParams {
    /// Retry/backoff policy.
    pub retry_policy: RetryPolicy,
    /// Max queued reconnect requests (best-effort control plane).
    pub reconnect_queue: usize,
    /// Maximum wait per stop call. A timeout preserves the owned running task.
    pub shutdown_timeout: Duration,
}

impl Default for SupervisorParams {
    fn default() -> Self {
        Self {
            retry_policy: RetryPolicy::default(),
            reconnect_queue: 8,
            shutdown_timeout: Duration::from_secs(10),
        }
    }
}

/// Handle to interact with a running supervisor loop.
#[derive(Clone)]
pub struct SupervisorHandle {
    cancel: CancellationToken,
    completion: Arc<Mutex<SupervisorCompletion>>,
    shutdown_timeout: Duration,
}

/// Evidence that a session could not be proved quiescent.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{reason}")]
pub struct ShutdownFailure {
    /// Stable diagnostic retained across repeated stop calls.
    pub reason: Arc<str>,
}

enum SupervisorCompletion {
    Running(JoinHandle<Result<(), ShutdownFailure>>),
    Finished(Result<(), ShutdownFailure>),
}

impl SupervisorHandle {
    /// Cancel and join the owner. Caller cancellation never detaches its task.
    ///
    /// A timeout or cleanup error requires quarantining this instance. Repeated
    /// calls observe the same owner and cannot create a replacement session.
    pub async fn stop(&self) -> Result<(), ShutdownFailure> {
        self.cancel.cancel();
        let deadline = Instant::now() + self.shutdown_timeout;
        let mut completion = time::timeout_at(deadline, self.completion.lock())
            .await
            .map_err(|_| ShutdownFailure {
                reason: Arc::from("supervisor shutdown deadline exceeded; owner retained"),
            })?;
        let result = match &mut *completion {
            SupervisorCompletion::Finished(result) => return result.clone(),
            SupervisorCompletion::Running(task) => match time::timeout_at(deadline, task).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => Err(ShutdownFailure {
                    reason: Arc::from(format!("supervisor task did not complete safely: {error}")),
                }),
                Err(_) => {
                    return Err(ShutdownFailure {
                        reason: Arc::from("supervisor shutdown deadline exceeded; owner retained"),
                    })
                }
            },
        };
        *completion = SupervisorCompletion::Finished(result.clone());
        result
    }
}

/// The supervision loop controller.
///
/// This struct is intended to be embedded in `SupervisedDriver`/`SupervisedPlugin`.
pub struct SupervisorLoop<C>
where
    C: Connector,
{
    connector: C,
    params: SupervisorParams,
    observer: Arc<dyn Observer>,
    span: Span,

    state_tx: Sender<Arc<ConnectionState>>,
    handle_cell: HandleCell<PublishedHandle<C::Handle>>,
    ingress: Option<Arc<dyn SampleIngress>>,

    cancel: CancellationToken,
}

struct PublishedHandle<H> {
    handle: Arc<H>,
    generation: Option<IngressGeneration>,
    connected: SessionGeneration,
}

impl<C> SupervisorLoop<C>
where
    C: Connector,
{
    /// Create a new supervisor loop with a custom observer.
    pub fn new(
        connector: C,
        params: SupervisorParams,
        observer: Arc<dyn Observer>,
        ingress: Option<Arc<dyn SampleIngress>>,
    ) -> (Self, Receiver<Arc<ConnectionState>>) {
        Self::new_with_span(connector, params, observer, Span::none(), ingress)
    }

    /// Create a new supervisor loop with a custom observer and a tracing span.
    pub fn new_with_span(
        connector: C,
        params: SupervisorParams,
        observer: Arc<dyn Observer>,
        span: Span,
        ingress: Option<Arc<dyn SampleIngress>>,
    ) -> (Self, Receiver<Arc<ConnectionState>>) {
        let init = ConnectionState::arc_now(Phase::Disconnected, 0);
        let (state_tx, state_rx) = watch::channel(init);
        let cancel = CancellationToken::new();
        (
            Self {
                connector,
                params,
                observer,
                span,
                state_tx,
                handle_cell: HandleCell::default(),
                ingress,
                cancel,
            },
            state_rx,
        )
    }

    /// Create a new supervisor loop with a no-op observer.
    pub fn new_noop(
        connector: C,
        params: SupervisorParams,
        ingress: Option<Arc<dyn SampleIngress>>,
    ) -> (Self, Receiver<Arc<ConnectionState>>) {
        Self::new(connector, params, Arc::new(NoopObserver), ingress)
    }

    /// Create a new supervisor loop with a no-op observer and a tracing span.
    pub fn new_noop_with_span(
        connector: C,
        params: SupervisorParams,
        span: Span,
        ingress: Option<Arc<dyn SampleIngress>>,
    ) -> (Self, Receiver<Arc<ConnectionState>>) {
        Self::new_with_span(connector, params, Arc::new(NoopObserver), span, ingress)
    }

    /// Subscribe to state snapshots.
    pub fn subscribe_state(&self) -> Receiver<Arc<ConnectionState>> {
        self.state_tx.subscribe()
    }

    /// Hot-load the current data-plane handle.
    pub fn load_handle(&self) -> Option<Arc<C::Handle>> {
        self.handle_cell
            .load()
            .map(|publication| Arc::clone(&publication.handle))
    }

    /// The delivery session counts successful publications, not dial attempts.
    pub(crate) fn delivery_handle(&self, expected: SessionGeneration) -> Option<Arc<C::Handle>> {
        let active = self.handle_cell.load()?;
        (active.connected == expected).then(|| Arc::clone(&active.handle))
    }

    /// Load exactly the association generation captured for this operation.
    pub fn load_handle_at_generation(&self, expected: IngressGeneration) -> Option<Arc<C::Handle>> {
        let publication = self.handle_cell.load()?;
        if publication.generation != Some(expected)
            || self.ingress.as_ref()?.generation().ok()? != expected
        {
            return None;
        }
        Some(Arc::clone(&publication.handle))
    }

    /// Invoke a connector-defined low-frequency capability.
    ///
    /// This intentionally does not require a published data-plane handle so
    /// callers can inspect connector-owned state even before the session reaches
    /// the Ready phase.
    pub async fn invoke_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: Context,
    ) -> NorthwardResult<Reply> {
        self.connector
            .invoke_capability(capability_id, request, context)
            .await
    }

    /// Read a driver-owned control-plane capability without requiring Ready state.
    pub async fn invoke_driver_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: Context,
    ) -> DriverResult<Reply> {
        self.connector
            .invoke_driver_capability(capability_id, request, context)
            .await
    }

    /// Start the background supervision task.
    pub fn start(self: Arc<Self>) -> SupervisorHandle {
        let cancel = self.cancel.clone();
        let span = self.span.clone();
        let shutdown_timeout = self.params.shutdown_timeout;
        let task = tokio::spawn(async move { self.run_loop().await }.instrument(span));
        SupervisorHandle {
            cancel,
            completion: Arc::new(Mutex::new(SupervisorCompletion::Running(task))),
            shutdown_timeout,
        }
    }

    async fn run_loop(self: Arc<Self>) -> Result<(), ShutdownFailure> {
        let run_result = self.run_attempts().await;
        let shutdown_result = self.shutdown_connector().await;
        match (run_result, shutdown_result) {
            (Ok(()), result) | (result, Ok(())) => result,
            (Err(run), Err(shutdown)) => Err(ShutdownFailure {
                reason: Arc::from(format!(
                    "{}; connector shutdown also failed: {}",
                    run.reason, shutdown.reason
                )),
            }),
        }
    }

    /// Join connector-scoped resources even when no session was ever started.
    pub async fn shutdown_connector(&self) -> Result<(), ShutdownFailure> {
        self.connector.shutdown().await.map_err(|error| {
            let reason: Arc<str> = Arc::from(error.to_string());
            let attempt = self.state_tx.borrow().attempt;
            self.publish_failure_and_state(
                Phase::Failed,
                attempt,
                FailureReport {
                    phase: FailurePhase::Run,
                    kind: FailureKind::ShutdownIncomplete,
                    summary: Arc::clone(&reason),
                    code: Some(Arc::from("connector_shutdown_failed")),
                },
            );
            ShutdownFailure { reason }
        })
    }

    async fn run_attempts(self: &Arc<Self>) -> Result<(), ShutdownFailure> {
        let mut retry = match RetryController::try_from(&self.params.retry_policy) {
            Ok(retry) => retry,
            Err(error) => {
                self.publish_failure_and_state(
                    Phase::Failed,
                    0,
                    FailureReport {
                        phase: FailurePhase::Connect,
                        kind: FailureKind::Fatal,
                        summary: Arc::from(error.to_string()),
                        code: Some(Arc::from("invalid_retry_policy")),
                    },
                );
                return Ok(());
            }
        };
        let (reconnect_tx, mut reconnect_rx) =
            mpsc::channel::<Arc<str>>(self.params.reconnect_queue.max(1));
        let reconnect = ReconnectHandle::new(reconnect_tx);

        let mut attempt: u64 = 0;
        let mut next_connected = Some(SessionGeneration::initial());

        loop {
            if self.cancel.is_cancelled() {
                self.publish_state(ConnectionState::arc_now(Phase::Disconnected, attempt));
                self.handle_cell.store(None);
                return Ok(());
            }

            attempt = attempt.saturating_add(1);
            self.publish_state(ConnectionState::arc_now(Phase::Connecting, attempt));

            let attempt_span =
                info_span!(parent: &self.span, "supervision-attempt", attempt = attempt);
            let attempt_cancel = self.cancel.child_token();
            let ctx = SessionContext {
                cancel: attempt_cancel.clone(),
                reconnect: reconnect.clone(),
                span: attempt_span,
                attempt,
            };

            let generation = match self
                .ingress
                .as_ref()
                .map(|ingress| ingress.generation())
                .transpose()
            {
                Ok(generation) => generation,
                Err(error) => {
                    let report = FailureReport {
                        phase: FailurePhase::Connect,
                        kind: FailureKind::Fatal,
                        summary: Arc::from(error.to_string()),
                        code: Some(Arc::from("inactive_ingress_generation")),
                    };
                    self.publish_failure_and_state(Phase::Failed, attempt, report);
                    return Ok(());
                }
            };

            // Phase A: connect
            let mut session = match self.connector.connect(ctx.clone()).await {
                Ok(s) => s,
                Err(err) => {
                    let report = self.build_failure_report(FailurePhase::Connect, &err);
                    match report.kind {
                        FailureKind::ShutdownIncomplete => {
                            let reason = Arc::clone(&report.summary);
                            self.publish_failure_and_state(Phase::Failed, attempt, report);
                            return Err(ShutdownFailure { reason });
                        }
                        FailureKind::Stop | FailureKind::Fatal => {
                            self.publish_failure_and_state(Phase::Failed, attempt, report);
                            return Ok(());
                        }
                        FailureKind::Retryable => {
                            if self.backoff_or_fail(&mut retry, attempt, report).await {
                                continue;
                            }
                            return Ok(());
                        }
                    }
                }
            };

            // Phase B: init
            self.publish_state(ConnectionState::arc_now(Phase::Initializing, attempt));
            if let Err(err) = session.init(&ctx).await {
                self.shutdown_session(&mut session, &ctx, attempt).await?;
                let report = self.build_failure_report(FailurePhase::Init, &err);
                match report.kind {
                    FailureKind::ShutdownIncomplete => {
                        let reason = Arc::clone(&report.summary);
                        self.publish_failure_and_state(Phase::Failed, attempt, report);
                        return Err(ShutdownFailure { reason });
                    }
                    FailureKind::Stop | FailureKind::Fatal => {
                        self.publish_failure_and_state(Phase::Failed, attempt, report);
                        return Ok(());
                    }
                    FailureKind::Retryable => {
                        if self.backoff_or_fail(&mut retry, attempt, report).await {
                            continue;
                        }
                        return Ok(());
                    }
                }
            }

            if self.cancel.is_cancelled()
                || self
                    .ingress
                    .as_ref()
                    .map(|ingress| ingress.generation().ok())
                    != generation.map(Some)
            {
                self.shutdown_session(&mut session, &ctx, attempt).await?;
                return Ok(());
            }

            // Phase C: connected/ready - publish handle
            let Some(connected) = next_connected else {
                self.shutdown_session(&mut session, &ctx, attempt).await?;
                self.publish_failure_and_state(
                    Phase::Failed,
                    attempt,
                    FailureReport {
                        phase: FailurePhase::Init,
                        kind: FailureKind::Fatal,
                        summary: Arc::from("connected session generation exhausted"),
                        code: Some(Arc::from("session_generation_exhausted")),
                    },
                );
                return Ok(());
            };
            next_connected = connected.checked_next();
            retry.reset();
            self.handle_cell.store(Some(Arc::new(PublishedHandle {
                handle: Arc::clone(session.handle()),
                generation,
                connected,
            })));
            self.publish_state(ConnectionState::arc_now(Phase::Connected, attempt));

            // Drain stale reconnect requests.
            while reconnect_rx.try_recv().is_ok() {}

            // Drive the session until completion, or interrupt by reconnect request / cancellation.
            let run_ctx = ctx.clone();
            // IMPORTANT:
            // `tokio::spawn` does NOT inherit the current tracing span by default.
            // We MUST instrument the spawned `run()` future with the attempt span so
            // per-channel / per-app dynamic log level overrides can work reliably.
            let run_span = run_ctx.span.clone();
            let owner = Arc::clone(self);
            let mut run_task = tokio::spawn(
                async move {
                    let result = session.run(run_ctx.clone()).await;
                    match owner
                        .shutdown_session(&mut session, &run_ctx, attempt)
                        .await
                    {
                        Ok(()) => result,
                        Err(error) => Ok(RunOutcome::Fatal(FailureReport {
                            phase: FailurePhase::Run,
                            kind: FailureKind::ShutdownIncomplete,
                            summary: error.reason,
                            code: Some(Arc::from("session_shutdown_failed")),
                        })),
                    }
                }
                .instrument(run_span),
            );

            enum StopReason<E> {
                Cancelled,
                Reconnect(Option<Arc<str>>),
                Done(Result<Result<RunOutcome, E>, JoinError>),
            }

            let reason: StopReason<<C::Session as Session>::Error> = tokio::select! {
                _ = self.cancel.cancelled() => StopReason::Cancelled,
                req = reconnect_rx.recv() => StopReason::Reconnect(req),
                join = &mut run_task => StopReason::Done(join),
            };

            let outcome = match reason {
                StopReason::Cancelled => {
                    self.handle_cell.store(None);
                    self.publish_state(ConnectionState::arc_now(Phase::Disconnected, attempt));
                    attempt_cancel.cancel();
                    match self.run_outcome(run_task.await) {
                        RunOutcome::Fatal(report) => RunOutcome::Fatal(report),
                        _ => RunOutcome::Disconnected,
                    }
                }
                StopReason::Reconnect(req) => {
                    self.handle_cell.store(None);
                    self.publish_state(ConnectionState::arc_now(Phase::Reconnecting, attempt));
                    attempt_cancel.cancel();
                    match self.run_outcome(run_task.await) {
                        RunOutcome::Fatal(report) => RunOutcome::Fatal(report),
                        _ => match req {
                            Some(reason) => RunOutcome::ReconnectRequested(reason),
                            None => RunOutcome::Disconnected,
                        },
                    }
                }
                StopReason::Done(join) => self.run_outcome(join),
            };

            // Clear handle before next attempt.
            self.handle_cell.store(None);

            match outcome {
                RunOutcome::Disconnected => {
                    self.publish_state(ConnectionState::arc_now(Phase::Disconnected, attempt));
                    if self.cancel.is_cancelled() {
                        return Ok(());
                    }
                    // reconnect based on policy (treated as retryable run failure)
                    let report = FailureReport {
                        phase: FailurePhase::Run,
                        kind: FailureKind::Retryable,
                        summary: Arc::<str>::from("disconnected"),
                        code: Some(Arc::<str>::from("disconnected")),
                    };
                    if self.backoff_or_fail(&mut retry, attempt, report).await {
                        continue;
                    }
                    return Ok(());
                }
                RunOutcome::ReconnectRequested(reason) => {
                    self.publish_state(ConnectionState::arc_now(Phase::Reconnecting, attempt));
                    // Reset retry on explicit reconnect (treat as healthy cycle boundary).
                    retry.reset();
                    let _ = reason;
                    continue;
                }
                RunOutcome::Fatal(report) => {
                    if report.kind == FailureKind::ShutdownIncomplete {
                        let reason = Arc::clone(&report.summary);
                        self.publish_failure_and_state(Phase::Failed, attempt, report);
                        return Err(ShutdownFailure { reason });
                    }
                    if report.kind == FailureKind::Retryable {
                        if self.backoff_or_fail(&mut retry, attempt, report).await {
                            continue;
                        }
                        return Ok(());
                    }
                    self.publish_failure_and_state(Phase::Failed, attempt, report);
                    return Ok(());
                }
            }
        }
    }

    async fn shutdown_session(
        &self,
        session: &mut C::Session,
        ctx: &SessionContext,
        attempt: u64,
    ) -> Result<(), ShutdownFailure> {
        self.handle_cell.store(None);
        ctx.cancel.cancel();
        self.publish_state(ConnectionState::arc_now(Phase::Disconnected, attempt));
        if let Err(error) = session.shutdown().await {
            let reason: Arc<str> = Arc::from(error.to_string());
            self.publish_failure_and_state(
                Phase::Failed,
                attempt,
                FailureReport {
                    phase: FailurePhase::Run,
                    kind: FailureKind::ShutdownIncomplete,
                    summary: Arc::clone(&reason),
                    code: Some(Arc::from("session_shutdown_failed")),
                },
            );
            return Err(ShutdownFailure { reason });
        }
        Ok(())
    }

    fn run_outcome(
        &self,
        join: Result<Result<RunOutcome, <C::Session as Session>::Error>, JoinError>,
    ) -> RunOutcome {
        match join {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                RunOutcome::Fatal(self.build_failure_report(FailurePhase::Run, &error))
            }
            Err(error) => RunOutcome::Fatal(FailureReport {
                phase: FailurePhase::Run,
                kind: FailureKind::ShutdownIncomplete,
                summary: Arc::from(format!("session owner did not complete safely: {error}")),
                code: Some(Arc::from("session_join_error")),
            }),
        }
    }

    fn publish_state(&self, state: Arc<ConnectionState>) {
        // The state is authoritative even with no active watcher. `send` would
        // discard the update when the last readiness waiter has unsubscribed.
        self.state_tx.send_replace(Arc::clone(&state));
        self.observer.on_state(state.as_ref());
    }

    fn publish_failure_and_state(&self, phase: Phase, attempt: u64, report: FailureReport) {
        self.observer.on_failure(&report);
        let report = Arc::new(report);
        let mut st = ConnectionState::now(phase, attempt);
        st.last_failure = Some(report);
        self.publish_state(Arc::new(st));
        self.handle_cell.store(None);
    }

    fn build_failure_report(
        &self,
        phase: FailurePhase,
        err: &<C::Session as Session>::Error,
    ) -> FailureReport {
        // NOTE:
        // We rely on the connector to classify and provide a low-cost summary string.
        let kind = self.connector.classify_error(phase, err);
        let summary = self.connector.error_summary(err);
        let code = self.connector.error_code(err);
        FailureReport {
            phase,
            kind,
            summary,
            code,
        }
    }

    async fn backoff_or_fail(
        &self,
        retry: &mut RetryController,
        attempt: u64,
        report: FailureReport,
    ) -> bool {
        self.observer.on_failure(&report);
        match retry.on_failure() {
            RetryDecision::RetryAfter(delay) => {
                let budget = retry.budget_snapshot();
                self.observer.on_backoff(delay, &budget);
                let mut st = ConnectionState::now(Phase::Reconnecting, attempt);
                st.backoff = Some(delay);
                st.last_failure = Some(Arc::new(report));
                st.budget = budget;
                self.publish_state(Arc::new(st));
                tokio::select! {
                    _ = self.cancel.cancelled() => {
                        self.publish_state(ConnectionState::arc_now(Phase::Disconnected, attempt));
                        false
                    },
                    _ = time::sleep(delay) => true,
                }
            }
            RetryDecision::Exhausted => {
                let mut st = ConnectionState::now(Phase::Failed, attempt);
                st.last_failure = Some(Arc::new(report));
                st.budget = RetryBudgetSnapshot {
                    exhausted: true,
                    remaining_hint: Some(0),
                };
                self.publish_state(Arc::new(st));
                false
            }
        }
    }
}
