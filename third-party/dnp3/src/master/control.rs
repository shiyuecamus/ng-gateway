//! Explicit permission and lifetime boundaries for native master control tasks.

use crate::{
    app::{control::CommandStatus, variations::Variation, FunctionCode, Iin},
    master::TaskError,
};
use std::{future::Future, pin::Pin, time::Instant};
use tokio_util::sync::CancellationToken;

/// One command item whose identity and value echo matched the submitted request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandItemStatus {
    /// Native object variation.
    pub variation: Variation,
    /// Native control index.
    pub index: u16,
    /// Exact status from the outstation.
    pub status: CommandStatus,
}

/// A fully correlated command response. Service acceptance is not field observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutcome {
    /// Select, Operate, or DirectOperate that produced this response.
    pub function: FunctionCode,
    /// Application sequence of the correlated response.
    pub sequence: u8,
    /// Exact internal indications accompanying the matched command objects.
    pub iin: Iin,
    /// Every command item in request order.
    pub items: Vec<CommandItemStatus>,
}

/// Host permission events. A native task cannot authorize its own side effects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlEvent {
    /// Commit permission for this exact next wire function.
    BeforeSend(FunctionCode),
    /// Persist the positively matched Select response before Operate is considered.
    Selected(CommandOutcome),
}

/// The host's durable permission owner; implementations must not send native I/O.
pub trait ControlGate: Send + Sync + 'static {
    /// Complete only after the host has durably accepted the event.
    fn record(
        &mut self,
        event: ControlEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send + '_>>;
}

/// One immutable absolute sending deadline and cancellation signal.
pub struct ControlOptions {
    pub(crate) lifetime: crate::util::lifetime::RequestLifetime,
    gate: Box<dyn ControlGate>,
}

impl ControlOptions {
    /// Create control authority supplied by the operation's host owner.
    pub fn new(
        deadline: Instant,
        cancellation: CancellationToken,
        gate: Box<dyn ControlGate>,
    ) -> Self {
        Self {
            lifetime: crate::util::lifetime::RequestLifetime::new(deadline, cancellation),
            gate,
        }
    }

    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.lifetime.deadline()
    }
    pub(crate) fn cancellation(&self) -> &CancellationToken {
        self.lifetime.cancellation()
    }

    pub(crate) fn check(&self) -> Result<(), TaskError> {
        if self.cancellation().is_cancelled() {
            return Err(TaskError::ControlCancelledBeforeSend);
        }
        if tokio::time::Instant::now() >= self.deadline() {
            return Err(TaskError::ControlExpiredBeforeSend);
        }
        Ok(())
    }

    pub(crate) async fn record(&mut self, event: ControlEvent) -> Result<(), TaskError> {
        self.check()?;
        let lifetime = self.lifetime.clone();
        tokio::select! {
            biased;
            _ = lifetime.cancellation().cancelled() => return Err(TaskError::ControlCancelledBeforeSend),
            _ = tokio::time::sleep_until(lifetime.deadline()) => return Err(TaskError::ControlExpiredBeforeSend),
            result = self.gate.record(event) => result?,
        }
        self.check()
    }
}

/// Failure to prove native task completion. Repeated shutdown retains this result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShutdownError {
    reason: String,
}
impl std::fmt::Display for ShutdownError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}
impl std::error::Error for ShutdownError {}

enum Completion {
    Running(tokio::task::JoinHandle<()>),
    Finished(Result<(), ShutdownError>),
}

/// The native task and its public channel remain one explicit lifetime owner.
pub struct OwnedMaster {
    channel: crate::master::MasterChannel,
    cancel: CancellationToken,
    completion: Completion,
}

impl OwnedMaster {
    /// Run a custom native I/O future with immediate cancellation and resumable completion.
    ///
    /// Dropping this owner cancels its future. Await [`Self::shutdown`] before
    /// creating a replacement, including when another shutdown waiter was cancelled.
    pub fn spawn(
        channel: crate::master::MasterChannel,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        let cancel = CancellationToken::new();
        let cancellation = cancel.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {},
                _ = future => {},
            }
            // Exiting drops the sole native IO future and its physical transport.
        });
        Self {
            channel,
            cancel,
            completion: Completion::Running(task),
        }
    }

    /// Run one built master attempt, preserving its transport through bounded retirement.
    #[cfg(feature = "unstable")]
    pub fn spawn_task(
        channel: crate::master::MasterChannel,
        task: crate::master::MasterTask,
        span: tracing::Span,
    ) -> Self {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let future = tracing::Instrument::instrument(
            async move {
                task.run_with_stop(Some(&stop)).await;
            },
            span,
        );
        Self {
            channel,
            cancel,
            completion: Completion::Running(tokio::spawn(future)),
        }
    }

    /// The command channel associated with this exact native owner.
    pub fn channel(&self) -> &crate::master::MasterChannel {
        &self.channel
    }

    /// The channel owned by this master during initial enable and association setup.
    pub fn channel_mut(&mut self) -> &mut crate::master::MasterChannel {
        &mut self.channel
    }

    /// Cancel and join the native owner. Caller cancellation preserves the join.
    pub async fn shutdown(&mut self) -> Result<(), ShutdownError> {
        self.cancel.cancel();
        self.wait_closed().await
    }

    /// Wait for natural task termination without granting reconnect permission.
    /// A cancelled waiter preserves this exact completion owner.
    pub async fn wait_closed(&mut self) -> Result<(), ShutdownError> {
        if let Completion::Running(task) = &mut self.completion {
            let result = task.await.map_err(|error| ShutdownError {
                reason: format!("DNP3 native owner failed: {error}"),
            });
            self.completion = Completion::Finished(result);
        }
        match &self.completion {
            Completion::Finished(result) => result.clone(),
            Completion::Running(_) => Err(ShutdownError {
                reason: "DNP3 native owner remains active".into(),
            }),
        }
    }
}

impl Drop for OwnedMaster {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
