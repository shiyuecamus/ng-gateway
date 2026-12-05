use crate::error::NGError;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use std::{
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    num::{NonZeroI32, NonZeroU32, NonZeroU64},
    sync::OnceLock,
};
use thiserror::Error;

/// A native network operation could not use its original request authority.
#[derive(Debug, Error)]
pub enum NetworkAdmissionError {
    /// The original operation's memory or worker budget was exhausted.
    #[error("native network admission capacity exhausted")]
    Capacity(#[source] IoError),
    /// The original absolute deadline expired.
    #[error("native network operation deadline exceeded")]
    Deadline(#[source] IoError),
    /// The original owner or a required operation interface became unavailable.
    #[error("native network operation unavailable")]
    Unavailable(#[source] IoError),
}

/// One exact phase of the three-file AP configuration lifecycle.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApFileStage {
    /// A preexisting durable intent blocks automatic replay.
    Pending,
    /// Inputs and native file types must be usable before publication.
    Prepare,
    /// The original transaction intent precedes every possible file mutation.
    Intent,
    /// All candidate files must be complete and synced before replacing a target.
    Stage,
    /// The original inode is preserved under a unique transaction-owned name.
    Preserve,
    /// One complete candidate replaces its intended target.
    Publish,
    /// Exact originals, including original absence, are restored after failure.
    Restore,
    /// A replacement inode is not owned by this transaction.
    Ownership,
    /// A durable decision retires only this transaction's staging and intent.
    Cleanup,
}

/// Native file failures keep a fixed representation after business cancellation.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Error)]
#[error("AP file change failed at {stage:?}, file={file}, kind={kind:?}, errno={code:?}")]
pub struct ApFileFault {
    /// Zero/env, one/hostapd, two/dnsmasq; three denotes transaction metadata.
    pub file: u8,
    /// The precise failed operation.
    pub stage: ApFileStage,
    /// Non-OS failures remain distinguishable from an absent errno.
    pub kind: StdErrorKind,
    /// Native errno is nonzero and needs no diagnostic String allocation.
    pub code: Option<NonZeroI32>,
}

impl ApFileFault {
    /// Preserve a native cause without retaining a new heap-allocated wrapper.
    pub fn new(file: u8, stage: ApFileStage, error: &IoError) -> Self {
        Self {
            file,
            stage,
            kind: error.kind(),
            code: error.raw_os_error().and_then(NonZeroI32::new),
        }
    }
}

/// The original failure and every independent recovery result remain observable.
#[derive(Debug)]
pub struct ApChangeEvidence {
    /// Original input, native I/O or service failure; never replaced by rollback failure.
    pub primary: NGError,
    /// Each file may fail restoration independently; all three are attempted when safe.
    pub restore: [Option<ApFileFault>; 3],
    /// Journal/directory retirement may fail even when all file originals were restored.
    pub metadata: Option<ApFileFault>,
    /// The original service could not be reloaded after confirmed file restoration.
    pub reload: Option<NGError>,
    /// An unretired intent requires explicit recovery and prohibits automatic replay.
    pub recovery_pending: bool,
}

/// Pre-admitted immutable error storage outlives the real native operation and last observer.
#[derive(Debug, Clone)]
pub struct ApChangeFailure {
    /// Concrete storage is allocated before the first possible file effect.
    evidence: Shared<OnceLock<ApChangeEvidence>>,
}

impl ApChangeFailure {
    /// Refuse before effects if the original process cannot retain complete failure evidence.
    pub fn reserve(original: &ByteBudget) -> StdResult<Self> {
        Ok(Self {
            evidence: Shared::try_new(original, OnceLock::new)?,
        })
    }

    /// Publish the first complete cause tree without allocating during rollback.
    pub fn record(self, evidence: ApChangeEvidence) -> Self {
        let _first = self.evidence.set(evidence);
        self
    }

    /// Borrow every original typed cause without cloning diagnostic Strings.
    pub fn evidence(&self) -> Option<&ApChangeEvidence> {
        self.evidence.get()
    }
}

impl Display for ApChangeFailure {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        match self.evidence() {
            Some(value) => write!(output, "AP configuration change failed: {}; restore={:?}; metadata={:?}; reload={:?}; recovery_pending={}", value.primary, value.restore, value.metadata, value.reload, value.recovery_pending),
            None => output.write_str("AP configuration change failure remains unpublished"),
        }
    }
}

impl StdError for ApChangeFailure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.evidence().map(|value| &value.primary as &dyn StdError)
    }
}

/// The three managed AP units have fixed identity and no caller-controlled service names.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub enum ApServiceUnit {
    /// Existing interface setup and its native recovery receipt.
    Setup = 0,
    /// AP beacon/authentication daemon.
    Hostapd = 1,
    /// AP DHCP/DNS daemon.
    Dnsmasq = 2,
}

impl ApServiceUnit {
    /// Dependency order is fixed for the installed managed AP stack.
    pub const ALL: [Self; 3] = [Self::Setup, Self::Hostapd, Self::Dnsmasq];
    /// Native service identity belongs to the semantic unit, not a caller string.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Setup => "ng-gateway-ap-setup.service",
            Self::Hostapd => "ng-gateway-hostapd.service",
            Self::Dnsmasq => "ng-gateway-dnsmasq.service",
        }
    }
    /// One copied identifier indexes fixed operation storage.
    pub const fn index(self) -> usize {
        self as usize
    }
    /// A fixed bit retains the operation's accepted/pending scope.
    pub const fn bit(self) -> u8 {
        1 << self.index()
    }
}

impl TryFrom<&str> for ApServiceUnit {
    type Error = IoError;
    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|unit| unit.name() == name)
            .ok_or_else(|| StdErrorKind::InvalidData.into())
    }
}

/// Native job actions are distinct from status observation and recovery bookkeeping.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub enum ApServiceAction {
    /// Read-only service state.
    Observe,
    /// Activate a managed unit.
    Start,
    /// Stop a managed unit.
    Stop,
    /// Restart one existing unit.
    Restart,
    /// Cancel only the positively acknowledged job.
    Cancel,
}

/// One exact original operation boundary at which native progress stopped.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApServiceStage {
    /// Original authority, receive capacity and immutable error storage precede effects.
    Prepare,
    /// Native state is an observation, never a fabricated inactive fallback.
    Observe,
    /// Match/subscription is installed before job enqueue.
    Subscribe,
    /// A durable intent precedes a possible control send.
    Intent,
    /// Method acknowledgement and terminal job completion are distinct.
    Send,
    /// The accepted numeric/path/unit job identity has not reached a known terminal result.
    Complete,
    /// Terminal job result and actual unit state must agree.
    Verify,
    /// Preaccepted recovery work retains independent failures.
    Rollback,
    /// Native subscription/intent retirement remains part of the real operation.
    Retire,
}

/// JobRemoved result strings become fixed validated values before the message can be released.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub enum ApJobResult {
    /// Actual job success.
    Done,
    /// Cancellation does not by itself prove unit inactivity.
    Canceled,
    /// Native manager job timeout.
    Timeout,
    /// Native unit execution failed.
    Failed,
    /// A required dependency failed.
    Dependency,
    /// The requested action was skipped.
    Skipped,
}

/// Stable causes remain observable after original business cancellation or data refusal.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApServiceReason {
    /// The original authority or its earlier deadline refused progress.
    Input(StdErrorKind),
    /// The original operation/accepted cleanup deadline elapsed.
    Deadline,
    /// The bus or service failed without inventing an inactive state.
    Bus,
    /// Native authorization explicitly refused the operation.
    Denied,
    /// A required unit is absent.
    Missing,
    /// A wire signature, identity, state or result is invalid.
    Malformed,
    /// Complete native payload exceeds its preaccepted receiver.
    OutputLimit,
    /// The bounded unmatched-event capacity was exhausted.
    EventLimit,
    /// The service name moved to a different native owner.
    PeerChanged,
    /// A previous durable operation prohibits automatic replay.
    Pending,
    /// A native preexisting job cannot be claimed by a new operation.
    Busy,
    /// Native filesystem failure retains its exact kind and errno separately.
    Native(StdErrorKind),
    /// The accepted job completed with a known non-success result.
    Job(ApJobResult),
    /// Known job completion does not match the required unit state.
    State,
}

/// One compact fault identifies the exact unit/action/job and keeps numeric native detail.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Error)]
#[error(
    "AP service {unit:?}/{action:?} failed at {stage:?}: {reason:?}; job={job:?}, errno={code:?}"
)]
pub struct ApServiceFault {
    /// Connection/subscription/intent faults have no unit yet.
    pub unit: Option<ApServiceUnit>,
    /// Requested operation or preaccepted compensation.
    pub action: ApServiceAction,
    /// The precise failed boundary.
    pub stage: ApServiceStage,
    /// Stable typed reason.
    pub reason: ApServiceReason,
    /// Positively acknowledged job identifier, never inferred from an active unit.
    pub job: Option<NonZeroU32>,
    /// Independent native errno when available.
    pub code: Option<NonZeroI32>,
}

impl ApServiceFault {
    /// Construct one fixed typed cause without formatting a diagnostic after a native effect.
    pub fn new(
        unit: Option<ApServiceUnit>,
        action: ApServiceAction,
        stage: ApServiceStage,
        reason: ApServiceReason,
        job: Option<u32>,
    ) -> Self {
        Self {
            unit,
            action,
            stage,
            reason,
            job: job.and_then(NonZeroU32::new),
            code: None,
        }
    }
}

/// A service failure retains the primary result and every attempted safe recovery result.
#[derive(Debug)]
pub struct ApServiceEvidence {
    /// The initial failure is never overwritten by cleanup.
    pub primary: ApServiceFault,
    /// Independent recovery failures for all three managed units.
    pub cleanup: [Option<ApServiceFault>; 3],
    /// Subscription retirement can fail separately from filesystem retirement.
    pub subscription: Option<ApServiceFault>,
    /// Durable metadata failure remains independently observable.
    pub metadata: Option<ApServiceFault>,
    /// Preexisting active units were not created by this operation.
    pub active_before: u8,
    /// This operation's accepted remote job scope.
    pub accepted: u8,
    /// Unconfirmed remote units/jobs remain unknown rather than zero.
    pub pending: u8,
    /// The persistent intent remains a restart/retry fence.
    pub recovery_pending: bool,
}

/// Error storage is allocated in the original process before the first possible native send.
#[derive(Debug, Clone)]
pub struct ApServiceFailure {
    evidence: Shared<OnceLock<ApServiceEvidence>>,
}

impl ApServiceFailure {
    /// Refuse before effects if complete primary/cleanup evidence cannot be retained.
    pub fn reserve(original: &ByteBudget) -> StdResult<Self> {
        Ok(Self {
            evidence: Shared::try_new(original, OnceLock::new)?,
        })
    }

    /// Publish one immutable complete failure tree without a late diagnostic allocation.
    pub fn record(self, value: ApServiceEvidence) -> Self {
        let _first = self.evidence.set(value);
        self
    }

    /// Borrow exact original outcomes through the last consumer.
    pub fn evidence(&self) -> Option<&ApServiceEvidence> {
        self.evidence.get()
    }
}

impl Display for ApServiceFailure {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        match self.evidence() {
            Some(value) => write!(output, "AP service operation failed: {:?}; cleanup={:?}; subscription={:?}; metadata={:?}; accepted={}, pending={}, recovery_pending={}", value.primary, value.cleanup, value.subscription, value.metadata, value.accepted, value.pending, value.recovery_pending),
            None => output.write_str("AP service operation failure remains unpublished"),
        }
    }
}

impl StdError for ApServiceFailure {}

/// The exact phase at which a temporary AP probe stopped making progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeStage {
    /// No physical probe may start while an older intent remains unresolved.
    Recovery,
    /// The durable intent must precede the first possible physical effect.
    Intent,
    /// Creating an interface and observing its native acknowledgement are separate facts.
    Create,
    /// The acknowledged interface must expose a complete, matching native identity.
    Identity,
    /// Bringing the confirmed interface up tests actual concurrent operation.
    Activate,
    /// Retirement includes native deletion and durable intent removal.
    Cleanup,
}

/// Fixed failure categories remain available after the business input is revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeReason {
    /// A persisted intent requires explicit recovery rather than automatic replay.
    PendingRecovery,
    /// The original caller was cancelled or otherwise fenced.
    Interrupted(StdErrorKind),
    /// The original business deadline or accepted cleanup deadline expired.
    Deadline,
    /// A native operation failed; its OS error or child exit code is retained separately.
    Native,
    /// No child was created, so this failure cannot conceal a create side effect.
    Spawn,
    /// Complete identity output exceeded its admitted fixed receiver.
    OutputLimit,
    /// Native identity was absent, malformed, duplicated, or referred to another interface.
    Identity,
    /// Durable intent I/O failed, or another file replaced this probe's intent.
    Journal,
}

/// One native failure, including independent termination and real-wait failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeFault {
    /// Stable semantic classification, independent of an allocated error string.
    pub reason: ProbeReason,
    /// Native errno/exit status, or negative Unix termination signal; `None` has no numeric detail.
    pub code: Option<NonZeroI32>,
    /// A failed process-group termination is retained alongside the primary failure.
    pub kill_error: Option<NonZeroI32>,
    /// A failed actual child wait is never silently treated as successful retirement.
    pub wait_error: Option<NonZeroI32>,
}

impl ProbeFault {
    /// Construct a fixed failure before any diagnostic rendering is attempted.
    pub const fn new(reason: ProbeReason, code: Option<i32>) -> Self {
        Self {
            reason,
            code: match code {
                Some(code) => NonZeroI32::new(code),
                None => None,
            },
            kill_error: None,
            wait_error: None,
        }
    }
}

/// Temporary-interface ownership and both failure outcomes survive business cancellation.
#[derive(Debug, Clone, Copy, Error)]
#[error("temporary AP probe identity={identity:?} failed at {stage:?}: {primary:?}; cleanup={cleanup:?}; intent_error={intent_error:?}; ifindex={ifindex:?}, wdev={wdev:?}; recovery_pending={recovery_pending}")]
pub struct ProbeFailure {
    /// The random 48-bit identity, or unknown when the preexisting intent is corrupt.
    pub identity: Option<u64>,
    /// Last confirmed kernel interface index, never an interface-name deletion authority.
    pub ifindex: Option<NonZeroU32>,
    /// Confirmed nl80211 wireless-device identity used for exact cleanup.
    pub wdev: Option<NonZeroU64>,
    /// The original failed operation.
    pub stage: ProbeStage,
    /// Primary failure is retained even if subsequent cleanup also fails.
    pub primary: ProbeFault,
    /// Independent cleanup failure, if any.
    pub cleanup: Option<ProbeFault>,
    /// Independent intent-update errno (`-1` without an OS code), retained even if deletion fails.
    pub intent_error: Option<NonZeroI32>,
    /// True only while the durable uncertainty fence has not been confirmed retired.
    pub recovery_pending: bool,
}

/// Network subsystem errors.
///
/// Covers failures in interface enumeration, D-Bus communication,
/// Wi-Fi operations, AP management, and platform-specific fallbacks.
#[derive(Error, Debug)]
pub enum NetworkError {
    #[error("Network operation not supported on this platform: {0}")]
    PlatformNotSupported(String),

    #[error("NetworkManager is not available: {0}")]
    NetworkManagerUnavailable(String),

    #[error("D-Bus communication error: {0}")]
    DBusError(String),

    #[error("Network interface not found: {0}")]
    InterfaceNotFound(String),

    #[error("Wi-Fi operation failed: {0}")]
    WifiError(String),

    #[error("Wi-Fi connection timed out after {timeout_secs}s for SSID '{ssid}'")]
    WifiConnectionTimeout { ssid: String, timeout_secs: u64 },

    #[error("Wi-Fi scan failed: {0}")]
    WifiScanFailed(String),

    #[error("AP hotspot error: {0}")]
    ApError(String),

    #[error("DNS configuration error: {0}")]
    DnsError(String),

    #[error("Interface configuration error: {0}")]
    ConfigError(String),

    #[error("Capability detection failed: {0}")]
    CapabilityDetectionFailed(String),

    #[error("Command execution failed: {command} — {reason}")]
    CommandFailed { command: String, reason: String },

    #[error("Invalid network configuration: {0}")]
    ValidationError(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("Network operation timed out: {0}")]
    Timeout(String),

    #[error("Wi-Fi connection profile not found: {0}")]
    WifiConnectionNotFound(String),

    #[error("Cannot forget Wi-Fi connection '{ssid}': deactivation failed — {reason}")]
    WifiForgetFailed { ssid: String, reason: String },
}

impl From<NetworkError> for NGError {
    fn from(e: NetworkError) -> Self {
        NGError::Error(e.to_string())
    }
}
