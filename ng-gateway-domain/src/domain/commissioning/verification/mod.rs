//! A receipt is evidence about one installation, configuration attempt and time window.

pub mod record;
use self::record::{ObservationDigest, ReceiptDigest};
use super::{comparison::SourceRow, invalid, publication::ChangeId, Authority};
use crate::{
    domain::configuration::ConfigurationRevision, error::NGResult,
    ports::channel_activation::Attempt,
};
use ng_gateway_models::commissioning::{EvidenceKind, Finding, VerificationState};
use ng_gateway_runtime::admission::ByteLease;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use uuid::Uuid;

identifier!(
    /// An observation window on one channel activation.
    RunId,"invalid verification window"
);
identifier!(
    /// One explicit independent target lookup.
    CheckId,"invalid verification inspection"
);

/// An explicit recheck may only narrow the original commissioned set.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// Empty selects every enabled readable member of the original change.
    pub points: Vec<i32>,
    /// Empty selects the original subscribed destinations for this revision.
    pub applications: Vec<i32>,
}

impl Scope {
    /// Reject duplicate, unordered or unbounded selectors rather than silently rewriting them.
    pub fn validate(&self) -> NGResult<()> {
        self.validate_limits(128)
    }

    /// A complete original publication can include more than a browser's recheck selection.
    pub fn validate_population(&self) -> NGResult<()> {
        self.validate_limits(1024)
    }

    fn validate_limits(&self, applications: usize) -> NGResult<()> {
        for (selection, limit) in [(&self.points, 4096), (&self.applications, applications)] {
            if selection.len() > limit
                || selection.first().is_some_and(|&id| id < 1)
                || selection.windows(2).any(|pair| pair[0] >= pair[1])
            {
                return Err(invalid(
                    "verification selections must be bounded sorted positive sets",
                ));
            }
        }
        Ok(())
    }
}

/// Exact published target requested by an operator.
#[derive(Clone, Debug)]
pub struct Recheck {
    /// Publication being rechecked, scoped to the caller.
    pub change_id: ChangeId,
    /// Installed channel.
    pub channel_id: i32,
    /// Previously published active version, never the implicit latest.
    pub revision: ConfigurationRevision,
    /// Subset chosen after the previous window closed.
    pub scope: Scope,
}

/// Only the coordinator may open automatic windows before the first formal sample.
pub enum Start {
    /// The only valid pre-activation phase.
    Automatic(Attempt),
    /// Registered after the active revision and operator have both been verified.
    Recheck(Authority, Recheck),
}

/// Frozen set of point identifiers admitted to one channel's real ingress.
pub struct Window {
    /// Server-issued identity.
    pub id: RunId,
    /// Host-issued owner. Never accepted from an API.
    pub attempt: Attempt,
    /// Sorted members of the actual projection.
    pub points: Vec<i32>,
    /// Time at which admission ends. The worker uses a monotonic deadline as well.
    pub deadline_ms: i64,
    /// Frozen subset of downstream destinations.
    pub applications: Vec<(i32, i64)>,
    /// Physical headroom for the projected scope.
    pub credit: ByteLease,
}

/// A committed fact. No mutable status flag is accepted from a client.
#[derive(Serialize)]
pub struct Fact {
    /// Point bound to the frozen projection.
    pub point_id: i32,
    /// Zero for production samples.
    pub app_id: i32,
    /// Empty for production samples.
    pub field: String,
    /// Bounded stage evidenced by this original.
    pub kind: EvidenceKind,
    /// Unambiguous identity of the committed sample, including generation and observation.
    pub sample_key: String,
    /// True for one admissible first good sample, including an already good first sample.
    pub qualified: bool,
    /// Lossless original bounded projection.
    pub fact: Box<RawValue>,
    /// Commit wall time or confirmed downstream time.
    pub observed_ms: i64,
}

/// Header small enough to include with every publication receipt.
#[derive(Clone, Debug)]
pub struct Summary {
    /// Stable server-issued identity.
    pub run_id: RunId,
    /// Original publication.
    pub change_id: ChangeId,
    /// Current or historical activation identity.
    pub attempt: Attempt,
    /// Earlier immutable window, if any.
    pub predecessor: Option<RunId>,
    /// Creation time in Unix milliseconds.
    pub started_ms: i64,
    /// Upper receipt boundary.
    pub deadline_ms: i64,
    /// End of drainage into durable storage.
    pub finished_ms: Option<i64>,
    /// Distinct selected read paths.
    pub expected: u32,
    /// Points having at least one retained observation.
    pub observed: u32,
    /// Points for which a good observation was retained.
    pub qualified: u32,
    /// Number of missed items, including terminal drainage.
    pub gaps: u64,
    /// Separate from channel readiness.
    pub state: VerificationState,
    /// Only an activated attempt can contribute evidence of commissioning.
    pub activated: bool,
}

/// A bounded read of one run. Only persisted facts are visible.
#[derive(Clone, Debug)]
pub struct Query {
    /// Stable window selected by the user.
    pub run_id: RunId,
    /// Exclusive positive point boundary, zero at the beginning.
    pub after: i32,
    /// Maximum number of points requested.
    pub limit: usize,
    /// Optional single point selector.
    pub point_id: Option<i32>,
    /// Optional target application filter.
    pub app_id: Option<i32>,
}

/// A bounded private delivery fact from the exact native ticket.
pub struct Destination {
    /// Original app route.
    pub app_id: i32,
    /// Classified by the host after receipt and output checks.
    pub kind: EvidenceKind,
    /// Original sample identity or unique inspection reference.
    pub sample_key: String,
    /// Actual output field, or the reason its location is unknown.
    pub field: String,
    /// The terminal confirmation time.
    pub observed_ms: i64,
    /// Immutable sink evidence.
    pub original: Box<RawValue>,
}

/// Retains members with no samples so coverage cannot appear better by omission.
pub struct Row {
    /// The installed identifier at the time of this change.
    pub point_id: i32,
    /// The original owning device.
    pub device_id: i32,
    /// The business key when published.
    pub key: String,
    /// Original engineering acquisition, absent for a direct configuration edit.
    pub source: Option<SourceRow>,
    /// Earliest captured sample, including bad quality.
    pub first: Option<Box<RawValue>>,
    /// First good sample when distinct from the first retained sample.
    pub subsequent_qualified: Option<Box<RawValue>>,
    /// The initial observation itself was good.
    pub first_qualified: bool,
    /// Observed outputs, independent of the current customer state.
    pub outputs: Vec<Destination>,
    /// Limit reached. An app-specific query can retrieve a single destination.
    pub more_outputs: bool,
}

/// One keyset page with its consistent counters.
pub struct Page {
    /// Persisted counts and status from the same database snapshot.
    pub summary: Summary,
    /// Requested production and downstream scope.
    pub scope: Scope,
    /// Ordered path results.
    pub rows: Vec<Row>,
    /// Continue strictly after this identifier.
    pub next: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// No URL, client verdict or payload is part of a browser's readback request.
pub struct Readback {
    /// A unique, owner-scoped inspection identity.
    pub check_id: CheckId,
    /// Original observation window.
    pub run_id: RunId,
    /// Exact confirmed operation on this installed route.
    pub delivery_id: Uuid,
    /// One committed read point.
    pub point_id: i32,
    /// The recorded consumer identity.
    pub app_id: i32,
}

#[serde_with::serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Immutable outcome of a host-initiated inspection. Digests bind actual source bytes only.
pub struct Inspection {
    /// The exact original query, never reused for another target.
    pub target: Readback,
    /// Deployment profile, if an authorized reader exists.
    pub reader: Option<String>,
    /// Outcome of the independently bounded comparison.
    pub finding: Finding,
    /// Hash of the complete independent response, if obtained.
    pub observed_sha256: Option<ObservationDigest>,
    /// Identity of the retained original as originally stored.
    pub receipt_sha256: ReceiptDigest,
    /// Host completion time as decimal Unix milliseconds.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub finished_ms: i64,
}
