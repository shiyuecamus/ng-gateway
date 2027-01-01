//! Supervision protocol traits: `Connector` and `Session`.
//!
//! This layer is implemented by southward drivers / northward plugins to plug into the unified
//! lifecycle controller (`SupervisorLoop`).
//!
//! # Key idea
//! - `Connector::connect()` establishes a session (transport + protocol handshake).
//! - `Session::init()` performs post-connect initialization that defines "Ready".
//! - `Session::run()` drives the session until disconnect/cancel/reconnect request.

use super::state::{FailureKind, FailurePhase, FailureReport};
use crate::{
    capability::{Context as CapabilityContext, Definition, Reply},
    error::{DriverError, DriverResult, NorthwardError, NorthwardResult},
    southward::{
        commissioning::{
            Context as CommissioningContext, Features, IsolatedTarget,
            Session as CommissioningSession,
        },
        concurrency::CollectorConcurrencyProfile,
        preparation::{Context, Resources},
        RuntimeChannel,
    },
};
use bytes::Bytes;
use mpsc::Sender;
use std::{error::Error as StdError, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::Span;

/// A cheap reconnect request handle injected into a session/handle.
///
/// Implementations MUST call `try_request_reconnect` (never `await`) to avoid blocking hot paths.
#[derive(Clone, Debug)]
pub struct ReconnectHandle {
    tx: Sender<Arc<str>>,
}

impl ReconnectHandle {
    pub(crate) fn new(tx: Sender<Arc<str>>) -> Self {
        Self { tx }
    }

    /// Best-effort reconnect request.
    ///
    /// Returns `true` if the request was enqueued, `false` otherwise.
    pub fn try_request_reconnect(&self, reason: impl Into<Arc<str>>) -> bool {
        self.tx.try_send(reason.into()).is_ok()
    }
}

/// Session execution outcome that the supervisor loop uses to decide the next phase.
#[derive(Debug)]
pub enum RunOutcome {
    /// Session terminated normally (treated as disconnected; may reconnect depending on policy).
    Disconnected,
    /// Session requests an immediate reconnect (without treating it as a failure).
    ReconnectRequested(Arc<str>),
    /// Session reported a classified fatal failure (stop reconnecting).
    Fatal(FailureReport),
}

/// Context injected into `Connector` and `Session` calls.
///
/// This contains control-plane signals and must be cheap to clone.
#[derive(Clone)]
pub struct SessionContext {
    /// Global cancellation for the supervised component.
    pub cancel: CancellationToken,
    /// Reconnect request handle (best-effort, bounded).
    pub reconnect: ReconnectHandle,
    /// A tracing span that contains stable labels (e.g., channel_id/app_id, type).
    ///
    /// Implementations should create child spans from this span when needed.
    pub span: Span,
    /// Supervision attempt counter (monotonic, starts from 1).
    pub attempt: u64,
}

impl SessionContext {
    /// Create a fatal failure report with a summary string.
    pub fn fatal(
        &self,
        phase: FailurePhase,
        summary: impl Into<Arc<str>>,
        code: Option<Arc<str>>,
    ) -> FailureReport {
        FailureReport {
            phase,
            kind: FailureKind::Fatal,
            summary: summary.into(),
            code,
        }
    }
}

/// Establish a `Session`.
#[async_trait::async_trait]
pub trait Connector: Send + Sync + 'static {
    /// No-IO logical bound for channel-specific immutable material compilation.
    fn preparation_bytes(_: &dyn RuntimeChannel) -> DriverResult<usize> {
        Ok(0)
    }
    /// Prepare without creating a connection, capture lease, or publishing revocation knowledge.
    async fn prepare_configuration(context: Context) -> DriverResult<Option<Arc<dyn Resources>>> {
        context.check()?;
        Ok(None)
    }

    /// Initialization context type for constructing this connector.
    type InitContext: Send + 'static;
    /// Data-plane handle type to publish when Ready.
    type Handle: Send + Sync + 'static;
    /// Session type that drives the connection lifecycle.
    type Session: Session<Handle = Self::Handle>;

    /// Construct the connector from initialization context.
    ///
    /// This is invoked by `ng_driver_factory!` / `ng_plugin_factory!` macro
    /// expansions on behalf of the host.
    ///
    /// # Async runtime semantics
    ///
    /// The returned future is **always polled on the plugin/driver's own
    /// `NG_RUNTIME`**. The macro-generated factory wraps the host call in
    /// `RuntimeAware{Plugin,Driver}Factory`, which:
    ///
    /// - spawns the inner future onto the plugin's runtime via
    ///   [`tokio::runtime::Handle::spawn`] (so the plugin's tokio TLS is
    ///   available throughout this future), and
    /// - guards the resulting [`tokio::task::JoinHandle`] with
    ///   [`tokio_util::task::AbortOnDropHandle`] so a host-side drop
    ///   (API timeout, request abort, parent cancellation) immediately
    ///   aborts this construction at its next `.await` point.
    ///
    /// Concretely, implementations may freely use any tokio primitive
    /// without manual runtime hops:
    ///
    /// - [`tokio::spawn`] for connector-scoped background tasks (cert
    ///   monitors, periodic refreshers, internal mailboxes, …),
    /// - [`tokio::time`] / [`tokio::fs`] / [`tokio::sync::*`] freely,
    /// - CPU-bound bootstrap only with an explicit concurrency and memory
    ///   budget and a completion owner that survives caller cancellation.
    ///
    /// # Cancellation contract
    ///
    /// This future MUST be cancel-safe. Any partial state created before
    /// an `.await` (temporary files, spawned tasks, allocated channels,
    /// background mailboxes) MUST be reclaimed via `Drop` or retained by an
    /// owner that later joins actual completion. Cancelling an awaited
    /// `spawn_blocking` handle does not stop its blocking closure; never use
    /// that pattern for mutating PKI, credentials or other durable state.
    /// Connector-scoped background work must be joined in [`Connector::shutdown`].
    ///
    /// # Where to do heavy work
    ///
    /// Heavy or one-shot bootstrap work belongs **here**, not in
    /// [`Connector::connect`]. The supervision `connect()` window is
    /// constrained by the host's `start_app_with_policy` timeout; anything
    /// that lives for the entire connector lifetime (PKI bootstrap,
    /// long-lived monitors, schema registries, persistent caches) should
    /// be initialised here so the supervision retry/backoff cycle stays
    /// tight and predictable.
    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized;

    /// Provide a best-effort, allocation-free concurrency capability profile **before**
    /// the data-plane handle becomes available.
    ///
    /// # Default
    /// Strict serialization (`serial()`).
    fn collector_concurrency_profile_hint(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::serial()
    }

    /// Establish the session (transport + protocol-level connect).
    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error>;

    /// Finish connector-scoped work after the final session has stopped.
    ///
    /// Implementations that own background tasks must cancel and join them here.
    /// A failed or cancelled shutdown must retain the same completion owner so
    /// a later call can observe the real terminal result.
    async fn shutdown(&self) -> Result<(), <Self::Session as Session>::Error> {
        Ok(())
    }

    /// Invoke a plugin/driver-specific low-frequency capability.
    ///
    /// # Notes
    /// This method is control-plane only and defaults to a stable "not
    /// supported" error so SDK-supervised components can expose optional
    /// runtime introspection without changing the hot-path data contracts.
    fn plugin_capabilities() -> &'static [Definition]
    where
        Self: Sized,
    {
        &[]
    }

    /// Observe through the original host admission, deadline and cancellation.
    async fn invoke_capability(
        &self,
        capability_id: &str,
        _request: Bytes,
        _context: CapabilityContext,
    ) -> NorthwardResult<Reply> {
        Err(NorthwardError::CapabilityNotSupported {
            capability_id: capability_id.to_string(),
        })
    }

    /// Pure commissioning capabilities of this protocol family.
    fn commissioning_features() -> Features
    where
        Self: Sized,
    {
        Features::NONE
    }

    /// Parse only the approved isolated target. Open follows successful host acceptance.
    fn prepare_isolated(
        _: IsolatedTarget,
        _: &CommissioningContext,
    ) -> DriverResult<Arc<dyn CommissioningSession>>
    where
        Self: Sized,
    {
        Err(DriverError::CapabilityNotSupported {
            capability_id: "commissioning.isolated".into(),
        })
    }

    /// Static driver observations, registered without constructing a live connection.
    fn driver_capabilities() -> &'static [Definition]
    where
        Self: Sized,
    {
        &[]
    }

    /// Driver-specific observational capability, independent of northward and control dispatch.
    async fn invoke_driver_capability(
        &self,
        capability_id: &str,
        _: Bytes,
        _: CapabilityContext,
    ) -> DriverResult<Reply> {
        Err(DriverError::CapabilityNotSupported {
            capability_id: capability_id.to_owned(),
        })
    }

    /// Classify an error as retryable/fatal/stop depending on the phase.
    ///
    /// # Notes
    /// - `Connect/Init/Run` may have different semantics.
    /// - This drives retry/budget decisions in `SupervisorLoop`.
    fn classify_error(
        &self,
        phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind;

    /// Build a UI/alert-friendly summary string for an error.
    fn error_summary(&self, err: &<Self::Session as Session>::Error) -> Arc<str> {
        Arc::<str>::from(err.to_string())
    }

    /// Optional stable error code for aggregation/alerting.
    fn error_code(&self, _err: &<Self::Session as Session>::Error) -> Option<Arc<str>> {
        None
    }
}

/// A single connected session lifecycle.
#[async_trait::async_trait]
pub trait Session: Send + 'static {
    /// Data-plane handle type to publish when Ready.
    type Handle: Send + Sync + 'static;
    /// Error type produced by this session.
    type Error: StdError + Send + Sync + 'static;

    /// The data-plane handle is always published as `Arc<Handle>`.
    ///
    /// This makes handle publish O(1) and prevents ambiguous "owned/clone" contracts.
    fn handle(&self) -> &Arc<Self::Handle>;

    /// Perform post-connect initialization that defines "Ready".
    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error>;

    /// Drive the session until disconnect/cancel/reconnect.
    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error>;

    /// Revoke admission and confirm that every attempt-owned native task and
    /// transport has stopped. Called after init failure and every run exit.
    /// Cancellation must preserve resource ownership so a later call can resume.
    async fn shutdown(&mut self) -> Result<(), Self::Error>;
}
