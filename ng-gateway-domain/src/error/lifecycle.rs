//! Typed application retirement evidence; original causes and owners are retained.

use crate::error::NGError;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use std::{
    error::Error,
    fmt, io,
    sync::{Arc, OnceLock},
};
use thiserror::Error;
use tokio::time::Instant;

/// A durable-state user must retire before the database can be closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownComponent {
    /// Process log cleanup task retirement.
    Logging,
    /// Gateway capabilities retirement.
    GatewayCapabilities,
    /// Gateway engineering retirement.
    GatewayEngineering,
    /// Gateway authentication retirement.
    GatewayAuthentication,
    /// Gateway control retirement.
    GatewayControl,
    /// Gateway configuration retirement.
    GatewayConfiguration,
    /// Gateway app configuration retirement.
    GatewayApps,
    /// Gateway forwarding tasks retirement.
    GatewayForwarding,
    /// Gateway northward event tasks retirement.
    GatewayNorthwardEvents,
    /// Gateway collector retirement.
    GatewayCollector,
    /// Gateway southward retirement.
    GatewaySouthward,
    /// Gateway revocations retirement.
    GatewayRevocations,
    /// Gateway northward retirement.
    GatewayNorthward,

    /// HTTP listeners, requests, UI preparation and WebSocket tasks.
    Web,
    /// Field protocol, control and northward owners.
    Gateway,
    /// The durable database pool and its journal.
    Database,
    /// Southward host log ingress task retirement.
    DriverLogIngress,
    /// Northward host log ingress task retirement.
    PluginLogIngress,
}

impl fmt::Display for ShutdownComponent {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Logging => "logging cleanup",
            Self::GatewayCapabilities => "gateway capabilities",
            Self::GatewayEngineering => "gateway engineering",
            Self::GatewayAuthentication => "gateway authentication",
            Self::GatewayControl => "gateway control",
            Self::GatewayConfiguration => "gateway configuration",
            Self::GatewayApps => "gateway app configuration",
            Self::GatewayForwarding => "gateway forwarding tasks",
            Self::GatewayNorthwardEvents => "gateway northward event tasks",
            Self::GatewayCollector => "gateway collector",
            Self::GatewaySouthward => "gateway southward",
            Self::GatewayRevocations => "gateway revocations",
            Self::GatewayNorthward => "gateway northward",

            Self::Web => "web",
            Self::Gateway => "gateway",
            Self::Database => "database",
            Self::DriverLogIngress => "driver log ingress",
            Self::PluginLogIngress => "plugin log ingress",
        })
    }
}

/// Failure of one actual shutdown stage, rather than a formatted copy of its cause.
#[derive(Debug, Error)]
pub enum ShutdownStageFailure {
    /// Late retirement preserves the original timeout and a subsequent real cause.
    #[error("{primary}; retirement also failed: {retirement}")]
    Retirement {
        /// The first original retirement failure.
        #[source]
        primary: Arc<ShutdownStageFailure>,
        /// Original late component failure; no String conversion.
        retirement: NGError,
    },
    /// The component returned an error; its complete typed cause remains available.
    #[error("{component} shutdown failed: {cause}")]
    Failed {
        /// The component whose owner could not confirm successful retirement.
        component: ShutdownComponent,
        /// The original component error.
        #[source]
        cause: NGError,
    },
    /// Waiting ended at the first absolute deadline; the resource owner is retained.
    #[error("{component} shutdown deadline exceeded; resource owner retained")]
    Deadline {
        /// The component whose retirement remains unconfirmed.
        component: ShutdownComponent,
        /// The original deadline, never renewed by a subsequent wait.
        deadline: Instant,
    },
}

/// Fixed-size shutdown evidence preserves every failed component independently.
#[derive(Debug)]
pub struct ShutdownFailure {
    /// Retained log cleanup task retirement evidence.
    pub logging: Option<ShutdownStageFailure>,
    /// Retained southward log ingress task retirement evidence.
    pub driver_log_ingress: Option<ShutdownStageFailure>,
    /// Retained northward log ingress task retirement evidence.
    pub plugin_log_ingress: Option<ShutdownStageFailure>,
    /// Listener/request/UI/stream retirement evidence.
    pub web: Option<ShutdownStageFailure>,
    /// Native/control/collection/northward retirement evidence.
    pub gateway: Option<ShutdownStageFailure>,
    /// Durable pool retirement evidence, when both users had already retired.
    pub database: Option<ShutdownStageFailure>,
}

impl fmt::Display for ShutdownFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separated = false;
        for failure in [
            &self.web,
            &self.gateway,
            &self.database,
            &self.logging,
            &self.driver_log_ingress,
            &self.plugin_log_ingress,
        ]
        .into_iter()
        .flatten()
        {
            if separated {
                output.write_str("; ")?;
            }
            fmt::Display::fmt(failure, output)?;
            separated = true;
        }
        if !separated {
            output.write_str("Application retirement is unconfirmed")?;
        }
        Ok(())
    }
}

impl Error for ShutdownFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        [
            &self.web,
            &self.gateway,
            &self.database,
            &self.logging,
            &self.driver_log_ingress,
            &self.plugin_log_ingress,
        ]
        .into_iter()
        .flatten()
        .next()
        .map(|failure| failure as &dyn Error)
    }
}

/// Admitted process shutdown evidence, retained through its last real observer.
/// Stage causes are now owned inline in `ShutdownFailure`; borrow them with
/// `as_ref()` through `evidence()` instead of retaining a separate stage Arc.
#[derive(Clone, Debug)]
pub struct ApplicationShutdownFailure {
    evidence: Shared<OnceLock<ShutdownFailure>>,
}

impl ApplicationShutdownFailure {
    /// Reserve the complete aggregate before any supervised service can start.
    pub fn new(original: &ByteBudget) -> io::Result<Self> {
        Ok(Self {
            evidence: Shared::try_new(original, OnceLock::new)?,
        })
    }

    /// Publish the first complete typed tree without allocating on failure.
    pub fn record(&self, failure: ShutdownFailure) -> Self {
        let _first = self.evidence.set(failure);
        self.clone()
    }

    /// Borrow the original immutable causes once retirement has published them.
    pub fn evidence(&self) -> Option<&ShutdownFailure> {
        self.evidence.get()
    }
}

impl fmt::Display for ApplicationShutdownFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.evidence() {
            Some(failure) => fmt::Display::fmt(failure, output),
            None => output.write_str("Application retirement remains unpublished"),
        }
    }
}

impl Error for ApplicationShutdownFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.evidence().and_then(|failure| failure.source())
    }
}

/// Fixed process refusals retain their diagnostic text without creating Strings.
/// Callers now match this typed cause instead of `InvalidStateError(String)`.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum ProcessStateError {
    /// Another initialization attempt already claimed this process.
    #[error("Invalid state error: Process initialization has already been claimed")]
    InitializationClaimed,
    /// The original startup duration cannot form a monotonic deadline.
    #[error("Configuration error: Startup deadline exceeds monotonic clock range")]
    StartupDeadlineRange,
    /// Another waiter currently retains the supervisor slot.
    #[error("Invalid state error: Process supervisor is already retained")]
    SupervisorRetained,
    /// The supervisor has already started once.
    #[error("Invalid state error: Process supervisor already started")]
    SupervisorStarted,
    /// No retained supervisor can confirm startup.
    #[error("Invalid state error: Process supervisor is absent")]
    SupervisorAbsent,
    /// The actual supervisor exited without publishing startup evidence.
    #[error("Invalid state error: Process supervisor exited without startup evidence")]
    StartupEvidenceAbsent,
    /// No terminal supervisor result has confirmed process exit.
    #[error("Invalid state error: Process exit remains unconfirmed")]
    ExitUnconfirmed,
    /// Startup must be polled under its entered runtime.
    #[error("Invalid state error: Process startup requires an entered runtime")]
    StartupRuntime,
    /// Equal numeric limits cannot substitute for the original admission owner.
    #[error("Invalid state error: Process startup requires the runtime's original configured admission owner")]
    AdmissionOwnerMismatch,
}

/// A real initialization stage whose original error must remain inspectable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StartupStage {
    /// Logging output and its retained cleanup worker.
    Logging,
    /// SQLite pool and boot initialization.
    Database,
    /// Host cache provider.
    Cache,
    /// Immutable permission authority construction.
    Permissions,
    /// Constructed gateway owners before activation.
    GatewayPrepare,
    /// Gateway topology, collection and background activation.
    GatewayStart,
    /// Prepared HTTP/UI owner construction.
    WebPrepare,
    /// UI preparation and listener activation.
    WebStart,
    /// The process lifecycle supervisor itself.
    Supervisor,
}

impl fmt::Display for StartupStage {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Logging => "logging",
            Self::Database => "database",
            Self::Cache => "cache",
            Self::Permissions => "permissions",
            Self::GatewayPrepare => "gateway preparation",
            Self::GatewayStart => "gateway activation",
            Self::WebPrepare => "web preparation",
            Self::WebStart => "web activation",
            Self::Supervisor => "process supervisor",
        })
    }
}

/// The original start witness was revoked; no replacement attempt is implied.
#[derive(Clone, Copy, Debug, Error)]
pub enum StartupInterrupted {
    /// The original process root was cancelled.
    #[error("original process startup was cancelled")]
    Cancelled,
    /// The process published readiness and completed retirement before returning a handle.
    #[error("the ready process completed retirement before startup returned")]
    RetiredAfterReady,
    /// The single original monotonic deadline expired.
    #[error("original process startup deadline exceeded")]
    Deadline {
        /// Original absolute deadline; subsequent waits never replace it.
        deadline: std::time::Instant,
    },
}

/// Startup and rollback evidence retain every original typed failure separately.
#[derive(Debug)]
pub struct StartupFailure {
    /// Last real initialization stage, rather than a guessed component name.
    pub stage: StartupStage,
    /// The first initialization, signal, cancellation or timeout error.
    pub primary: NGError,
    /// A late initialization error that must not be masked by cancellation.
    pub retirement: Option<NGError>,
    /// Cleanup failure; a primary failure never disappears after cleanup.
    pub cleanup: Option<NGError>,
}

impl fmt::Display for StartupFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{} startup failed: {}", self.stage, self.primary)?;
        if let Some(error) = &self.retirement {
            write!(output, "; initialization retirement failed: {error}")?;
        }
        if let Some(error) = &self.cleanup {
            write!(output, "; rollback failed: {error}")?;
        }
        Ok(())
    }
}

impl Error for StartupFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.primary)
    }
}

/// One terminal process failure, admitted before any supervised initialization.
/// Clones retain its original physical storage through the final observer.
#[derive(Clone, Debug)]
pub struct ProcessFailure {
    cause: Shared<OnceLock<ProcessFailureCause>>,
}

/// Startup rollback and normal retirement preserve their distinct typed causes.
/// Exactly one field is populated before publication; both fit in the admitted cell.
#[derive(Debug)]
struct ProcessFailureCause {
    startup: Option<StartupFailure>,
    retirement: Option<NGError>,
}

impl ProcessFailure {
    /// Admit the complete terminal slot before constructing any process worker.
    pub fn new(original: &ByteBudget) -> io::Result<Self> {
        Ok(Self {
            cause: Shared::try_new(original, OnceLock::new)?,
        })
    }

    /// Publish startup and completed rollback evidence without another allocation.
    /// The supervisor is the sole writer; join failure publishes only after join.
    /// A subsequent publication retains the first terminal failure unchanged.
    pub fn record_startup(&self, failure: StartupFailure) -> Self {
        let _first = self.cause.set(ProcessFailureCause {
            startup: Some(failure),
            retirement: None,
        });
        self.clone()
    }

    /// Publish a real retirement failure in the already admitted terminal slot.
    /// The same single-writer and first-failure rules apply to this publication.
    pub fn record_retirement(&self, failure: NGError) -> Self {
        let _first = self.cause.set(ProcessFailureCause {
            startup: None,
            retirement: Some(failure),
        });
        self.clone()
    }
}

impl fmt::Display for ProcessFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.source() {
            Some(failure) => fmt::Display::fmt(failure, output),
            None => output.write_str("Process failure remains unpublished"),
        }
    }
}

impl Error for ProcessFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let cause = self.cause.get()?;
        if let Some(failure) = &cause.startup {
            Some(failure)
        } else {
            cause
                .retirement
                .as_ref()
                .map(|failure| failure as &dyn Error)
        }
    }
}

/// Fixed twelve-stage evidence for actual gateway owners and native tasks.
#[derive(Debug)]
pub struct GatewayShutdownFailure {
    /// Stable stage ordering is the gateway's real shutdown dependency order.
    pub failures: [Option<Arc<ShutdownStageFailure>>; 12],
}
impl fmt::Display for GatewayShutdownFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separated = false;
        for error in self.failures.iter().flatten() {
            if separated {
                output.write_str("; ")?;
            }
            fmt::Display::fmt(error.as_ref(), output)?;
            separated = true;
        }
        Ok(())
    }
}
impl Error for GatewayShutdownFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.failures
            .iter()
            .flatten()
            .next()
            .map(|error| error.as_ref() as &dyn Error)
    }
}
