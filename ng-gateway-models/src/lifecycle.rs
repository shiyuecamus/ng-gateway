//! Confirmed process-local publication facts and installation run identity.

use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    ops::AddAssign,
    time::Instant,
};
use uuid::Uuid;

/// The end of the final forwarding pass after every producer has been fenced and joined.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ForwardingWatermark {
    /// Number of published source notifications through the final producer fence.
    pub publication_wakes: u64,
    /// Snapshot dispatches offered by the final reconciliation pass.
    pub final_dispatches: u64,
    /// Final dispatches accepted locally by all eligible destinations.
    pub fully_admitted_dispatches: u64,
}

/// Issued deliveries still held at a retirement fence, grouped by their actual terminal evidence.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryDrain {
    pub captured: u64,
    pub broker_acknowledged: u64,
    pub transport_flushed: u64,
    pub applied_locally: u64,
    pub not_applicable: u64,
    pub rejected: u64,
    pub unconfirmed: u64,
}

impl AddAssign for DeliveryDrain {
    fn add_assign(&mut self, rhs: Self) {
        self.captured = self.captured.saturating_add(rhs.captured);
        self.broker_acknowledged = self
            .broker_acknowledged
            .saturating_add(rhs.broker_acknowledged);
        self.transport_flushed = self.transport_flushed.saturating_add(rhs.transport_flushed);
        self.applied_locally = self.applied_locally.saturating_add(rhs.applied_locally);
        self.not_applicable = self.not_applicable.saturating_add(rhs.not_applicable);
        self.rejected = self.rejected.saturating_add(rhs.rejected);
        self.unconfirmed = self.unconfirmed.saturating_add(rhs.unconfirmed);
    }
}

/// Installation evidence for a single process run. A missing watermark means the durable
/// producer/forwarder boundary was never confirmed, including startup failure and process loss.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunRecord {
    /// Unique identity across host restarts.
    pub id: Uuid,
    /// UTC millisecond timestamp captured at startup.
    pub started_at_ms: i64,
    /// Last durable local forwarding boundary for this run.
    pub watermark: Option<ForwardingWatermark>,
}

/// Availability of the installed field and configuration owners, independent of broker reachability.
#[derive(Clone, Copy, Debug, Default)]
pub struct BusinessReadiness {
    pub control: bool,
    pub configuration: bool,
    pub channels: usize,
    pub connected_channels: usize,
}

/// Read-only process facts exposed through the authorized management diagnostics.
#[derive(Clone, Copy, Debug)]
pub struct ProcessInspection {
    pub phase: &'static str,
    pub startup_stage: &'static str,
    pub live: bool,
    pub management: bool,
    pub persistence: bool,
    /// Used and maximum bytes on this installation's managed aggregate.
    pub managed_memory: (usize, usize),
    /// Used and maximum bytes on the runtime category of the same aggregate.
    pub runtime_memory: (usize, usize),
    /// Charged driver models across staged, live, and still-referenced generations.
    /// The local ceiling belongs to the same managed aggregate as runtime memory.
    pub driver_model_memory: (usize, usize),
    pub business: BusinessReadiness,
    pub run_id: Option<Uuid>,
    pub previous: Option<RunRecord>,
    /// A clean or failed receipt belongs to the same persisted run ID. Missing evidence is unconfirmed.
    pub previous_deliveries: Option<DeliveryDrain>,
    pub previous_outcome: Option<&'static str>,
}

/// A real initialization stage whose original error must remain inspectable.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum StartupStage {
    /// Logging output and its retained cleanup worker.
    Logging,
    /// SQLite pool and boot initialization.
    Database,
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

impl StartupStage {
    /// Decode the internal atomic stage discriminant.
    pub fn from_discriminant(value: u8) -> Self {
        match value {
            v if v == Self::Logging as u8 => Self::Logging,
            v if v == Self::Database as u8 => Self::Database,
            v if v == Self::Permissions as u8 => Self::Permissions,
            v if v == Self::GatewayPrepare as u8 => Self::GatewayPrepare,
            v if v == Self::GatewayStart as u8 => Self::GatewayStart,
            v if v == Self::WebPrepare as u8 => Self::WebPrepare,
            v if v == Self::WebStart as u8 => Self::WebStart,
            _ => Self::Supervisor,
        }
    }

    /// Stable label for authenticated diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Logging => "logging",
            Self::Database => "database",
            Self::Permissions => "permissions",
            Self::GatewayPrepare => "gateway_prepare",
            Self::GatewayStart => "gateway_start",
            Self::WebPrepare => "web_prepare",
            Self::WebStart => "web_start",
            Self::Supervisor => "supervisor",
        }
    }
}

impl Display for StartupStage {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str(match self {
            Self::Logging => "logging",
            Self::Database => "database",
            Self::Permissions => "permissions",
            Self::GatewayPrepare => "gateway preparation",
            Self::GatewayStart => "gateway activation",
            Self::WebPrepare => "web preparation",
            Self::WebStart => "web activation",
            Self::Supervisor => "process supervisor",
        })
    }
}

/// Finite scheduler roles; per-instance identity is kept out of metric labels.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TaskRole {
    ProcessSupervisor,
    HttpServer,
    TelemetryForwarder,
    NorthwardIngress,
    SqliteWriter,
    LogOverrideExpiry,
}

/// The business identity that owns a task, independently of Tokio's executor-local ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TaskOwner {
    Process(Uuid),
    Channel(i32),
    Application(i32),
}

/// A late completion belongs to this exact role, owner and generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TaskInstanceKey {
    pub role: TaskRole,
    pub owner: TaskOwner,
    pub generation: u64,
}

/// Resident owners may succeed only after an explicit stop; a single job may complete normally.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskLifetime {
    Resident,
    Once,
}

/// Faults outside the process scope are reported to their own component.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultScope {
    Process,
    Owner,
}

/// A completed cancellation can be acceptable only at an explicitly permitted boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskCancellation {
    AtStop,
    JoinOnly,
}

/// Immutable admission and fault policy for one supervised task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskSpec {
    /// Stage that installed the original execution owner.
    pub installed_at: StartupStage,
    pub key: TaskInstanceKey,
    pub lifetime: TaskLifetime,
    pub fault_scope: FaultScope,
    pub cancellation: TaskCancellation,
}

/// Terminal categories describe the real join and distinguish an unrequested resident exit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskExit {
    Completed,
    Stopped,
    CancelledAtStop,
    UnexpectedReturn,
    Failed,
    Panicked,
    Cancelled,
}

impl TaskRole {
    /// Number of finite roles used for bounded terminal snapshots and metrics.
    pub const COUNT: usize = Self::LogOverrideExpiry as usize + 1;

    /// Stable label used for operator readback and low-cardinality metrics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProcessSupervisor => "process_supervisor",
            Self::HttpServer => "http_server",
            Self::TelemetryForwarder => "telemetry_forwarder",
            Self::NorthwardIngress => "northward_ingress",
            Self::SqliteWriter => "sqlite_writer",
            Self::LogOverrideExpiry => "log_override_expiry",
        }
    }
}

impl TaskExit {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Stopped => "stopped",
            Self::CancelledAtStop => "cancelled_at_stop",
            Self::UnexpectedReturn => "unexpected_return",
            Self::Failed => "failed",
            Self::Panicked => "panicked",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Bounded process-end facts. Per-instance failures retain their original cause in the application owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShutdownReport {
    /// Business identity of the supervisor that confirmed terminal retirement.
    pub supervisor: TaskInstanceKey,
    /// The original process-local absolute shutdown deadline.
    pub deadline: Instant,
    /// Number of actual completed joins, including fault terminals.
    pub joined: u64,
    /// Number of joins that produced an unexpected result.
    pub faults: u64,
}
