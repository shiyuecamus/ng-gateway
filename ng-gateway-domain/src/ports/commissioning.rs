//! The installed gateway owns all drafts. No method may issue a protocol request.

use super::{
    channel_activation::Attempt,
    configuration_write::{ConfigurationCommitAuthority, Pending},
    engineering_publication::PublicationMeter,
    topology::{ChannelInput, ChannelTopologyInput},
};
use crate::{
    authentication::AuthenticatedPrincipal,
    domain::{
        commissioning::{
            candidate::{Declaration, SelectionChange},
            comparison::{Fragment, Page as ComparisonPage, Query as ComparisonQuery, Resolve},
            history::{Page as HistoryPage, Query as HistoryQuery},
            iec61850::{MappingRef, Project, Worksheet, WorksheetOrigin},
            inventory::{Request, Summary},
            limits::{Assessed, Capacity, OriginalLimits},
            publication::{
                AuthorizedReceipt, ChangeId, Confirmation, IntentDigest, Preview, Receipt,
                ReviewContext,
            },
            task::{ChannelScope, Operation, Options, Progress, Start},
            verification::{
                Fact, Inspection, Page, Query, Readback, Recheck, RunId, Start as VerificationStart,
            },
            Authority, CandidatePage, Draft, DraftPage, DraftVersion, Edit, List, NewDraft,
            PageRequest, Source, Target,
        },
        configuration::{
            edit::{Basis, Discard, Review},
            ConfigurationChange,
        },
        control::{
            access::{Access, Address, SetAccess},
            feedback::Requirement,
            ControlCapacity,
        },
        engineering_publication::{PublicationPreview, PublicationRequest},
    },
    error::NGResult,
    ports::engineering::EngineeringOutput,
    web::input::RequestInput,
};
use async_trait::async_trait;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{engineering::AssetDigest, ui_schema::workbook::commissioning::Table};
use serde_json::value::RawValue;
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    mem::size_of,
    net::SocketAddr,
    sync::Arc,
    time::Instant,
};
use uuid::Uuid;

/// Captured at authenticated request entry. This context is never decoded from a payload.
#[derive(Clone, Debug)]
pub struct Operator {
    /// Original login and credential generation.
    pub principal: AuthenticatedPrincipal,
    /// Monotonic arrival, including time already spent uploading a request.
    pub received_at: Instant,
}

/// Only these actions may be initiated by an untrusted editor. Source provenance,
/// task generations and publication grants are created by the host.
pub enum Revision {
    /// Explicit change to draft bindings, not to a running channel.
    Target(Target),
    /// Frozen per-item or filter selection.
    Select(SelectionChange),
    /// Resolve a single conflicting projection without changing its scope or grants.
    Resolve(Resolve),
    /// A manually entered declaration never carries observed samples.
    Manual {
        label: String,
        entries: Vec<Declaration>,
    },
    /// Original engineering table bytes, distinct from a manual declaration.
    Project {
        label: String,
        original: Box<RawValue>,
    },
    /// Static workbook after the host completed archive preflight and literal cell validation.
    Workbook { label: String, table: Table },
    /// Refer to a validated engineering asset on this installation.
    Asset { label: String, digest: AssetDigest },
    /// Clear one previously staged IEC worksheet, without touching the installed configuration.
    ClearMapping,
    /// Retire unpublished work only.
    Close,
}

/// Local history, including source coverage and the original submission.
pub struct DraftDetail {
    /// Latest consistent draft revision.
    pub draft: Draft,
    /// All complete source identities for this revision, including incomplete coverage.
    pub sources: Vec<Source>,
    /// Actual acquisition this session can resume inspecting, never a request to open a connection.
    pub task_id: Option<Uuid>,
    /// Active physical connection, matching policy and generation.
    pub observable: bool,
    /// Explicitly authorized non-production destination. Never an inferred range.
    pub isolated_endpoint: Option<SocketAddr>,
}

/// Management access never sees SQLite, raw handles or the ability to assert live evidence.
#[async_trait]
pub trait Commissioning: Send + Sync {
    /// Release exactly one still-unsubmitted management preview.
    async fn discard(&self, actor: Operator, review: Discard) -> NGResult<()>;
    /// Preview one permission-checked management form or complete parsed workbook.
    async fn propose(
        &self,
        actor: Operator,
        basis: Basis,
        command: RequestInput<ConfigurationChange>,
    ) -> RequestInput<NGResult<Assessed<Review>>>;
    /// Current driver registrations and permitted local workflows, without opening transports.
    async fn options(&self, actor: Operator) -> NGResult<Options>;
    /// Recover only the authenticated worksheet selected by this draft and revision.
    async fn worksheet(
        &self,
        actor: Operator,
        version: DraftVersion,
        origin: WorksheetOrigin,
    ) -> NGResult<EngineeringOutput<Worksheet>>;
    /// Recompile an IEC proposal and seal its exact result under the original draft version.
    async fn stage_iec61850(
        &self,
        actor: Operator,
        version: DraftVersion,
        digest: AssetDigest,
        input: RequestInput<PublicationRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<PublicationPreview>>>;
    /// Query only a previously registered independent downstream reader.
    async fn inspect(&self, actor: Operator, request: Readback) -> NGResult<Inspection>;
    /// Start a new passive window on the same active binding. Never replay or poll devices.
    async fn recheck(&self, actor: Operator, request: Recheck) -> NGResult<RunId>;
    /// Read one authorized durable evidence page.
    async fn verification(&self, actor: Operator, query: Query) -> NGResult<Page>;
    /// Review per-application write grants for an installed target.
    async fn control_access(&self, actor: Operator, address: Address) -> NGResult<Access>;
    /// Revise application grants without reopening the physical connection.
    async fn update_access(
        &self,
        actor: Operator,
        request: RequestInput<SetAccess>,
    ) -> RequestInput<NGResult<Access>>;
    /// Admit a new user-requested task tied to one immutable target version.
    async fn start(
        self: Arc<Self>,
        actor: Operator,
        version: DraftVersion,
        request: Start,
    ) -> NGResult<Progress>;
    /// Read the existing task without starting any additional network work.
    async fn task(&self, actor: Operator, id: Uuid) -> NGResult<Progress>;
    /// Issue one operation on an explicitly authorized, still-live lab connection.
    async fn command(
        &self,
        actor: Operator,
        id: Uuid,
        version: DraftVersion,
        command: Operation,
    ) -> NGResult<Progress>;
    /// Stop accepting work and request the controlled retirement of this task.
    async fn stop(&self, actor: Operator, id: Uuid) -> NGResult<Progress>;
    /// Create a resumable local draft for any of the three starting states.
    async fn open(&self, actor: Operator, input: NewDraft) -> NGResult<DraftVersion>;
    /// List resumable work for the actual caller.
    async fn directory(&self, actor: Operator, list: List) -> NGResult<DraftPage>;
    /// Read one local draft without network side effects.
    async fn detail(&self, actor: Operator, id: Uuid) -> NGResult<DraftDetail>;
    /// Apply edits and attach a source only after fully validating it.
    async fn revise(
        &self,
        actor: Operator,
        version: DraftVersion,
        edit: Revision,
    ) -> NGResult<DraftVersion>;
    /// Read a bounded frozen page, never a live continuation.
    async fn versions(&self, actor: Operator, query: HistoryQuery) -> NGResult<HistoryPage>;
    /// Classify an immutable source before selection.
    async fn inventory(&self, actor: Operator, request: Request) -> NGResult<Summary>;
    /// Read a bounded page of an immutable source.
    async fn browse(&self, actor: Operator, request: PageRequest) -> NGResult<CandidatePage>;
    /// Validate the exact current target and freeze its impact without changing production.
    async fn comparison(&self, actor: Operator, query: ComparisonQuery)
        -> NGResult<ComparisonPage>;
    /// Prepare a complete publication and its immutable, paginated comparison.
    async fn review(&self, actor: Operator, version: DraftVersion) -> NGResult<Assessed<Preview>>;
    /// Submit one immutable, acknowledged change through the configuration owner.
    async fn publish(
        &self,
        actor: Operator,
        request: RequestInput<Confirmation>,
    ) -> RequestInput<NGResult<AuthorizedReceipt>>;
    /// Resolve the exact authenticated submission and actual activation state.
    async fn result(&self, actor: Operator, id: ChangeId) -> NGResult<AuthorizedReceipt>;
}

/// Mutations use the bounded installation writer. Reads bind both account and installation.
#[async_trait]
pub trait CommissioningStore: Send + Sync {
    /// Read all three durable quota owners without enumerating historical rows.
    async fn capacity(&self, access: Authority, original: OriginalLimits) -> NGResult<Capacity>;
    /// Keep the original exclusive draft claim through the writer's final decision.
    async fn discard_edit(
        &self,
        access: Authority,
        review: Discard,
        claim: Arc<()>,
    ) -> NGResult<()>;
    /// Match an immutable management review under the current account and policy.
    async fn pending_edit(
        &self,
        access: Authority,
        version: DraftVersion,
        budget: &ByteBudget,
    ) -> NGResult<Option<Pending>>;
    /// Append one independent comparison without changing an original delivery.
    async fn inspection(&self, access: Authority, result: Inspection) -> NGResult<()>;
    /// Freeze a new production window before attaching to actual committed observations.
    async fn begin_window(
        &self,
        start: VerificationStart,
        budget: ByteBudget,
    ) -> NGResult<Option<Window>>;
    /// Persist a bounded immutable chunk, with summary counters in the same transaction.
    async fn record(&self, run: RunId, entries: &[Fact]) -> NGResult<()>;
    /// Persist a monotone lower bound for missed originals while this window is active.
    async fn checkpoint_gaps(&self, run: RunId, gaps: u64) -> NGResult<()>;
    /// Close only this run. Recompute its terminal state from actual evidence.
    async fn seal(&self, run: RunId, gaps: u64, interrupted: bool) -> NGResult<()>;
    /// Read header and keyset page under the same installation and authorization.
    async fn verification(
        &self,
        access: Authority,
        query: Query,
        max_bytes: usize,
    ) -> NGResult<Page>;
    /// Inspect one active control target under a verified policy revision.
    async fn control_access(&self, access: Authority, address: Address) -> NGResult<Access>;
    /// Verify the exact original preview and commit grants and audit together.
    async fn update_access(&self, access: Authority, request: SetAccess) -> NGResult<Access>;
    /// An isolated network grant must not overlap a production association, even via a new draft.
    async fn require_isolation(&self, access: Authority, endpoint: SocketAddr) -> NGResult<()>;
    /// Derive a task target from current installed facts rather than client assertions.
    async fn channel_scope(
        &self,
        access: Authority,
        version: DraftVersion,
        isolated: bool,
    ) -> NGResult<ChannelScope>;
    /// Reclaim one bounded page. Startup may also retire abandoned unsealed
    /// sources before any user task can attach to the new process.
    async fn reclaim(&self, startup: bool) -> NGResult<bool>;

    /// Create or resolve the original idempotent draft without installing a channel.
    async fn create(&self, access: Authority, draft: NewDraft) -> NGResult<DraftVersion>;

    /// Apply one versioned edit. Published data is never changed here.
    async fn edit(
        &self,
        access: Authority,
        version: DraftVersion,
        edit: Edit,
    ) -> NGResult<DraftVersion>;

    /// Return recent editable drafts for one account, newest first.
    async fn drafts(&self, access: Authority, list: List) -> NGResult<DraftPage>;

    /// Read a resumable draft, including an original submission after a lost response.
    async fn draft(&self, access: Authority, draft_id: Uuid) -> NGResult<Draft>;

    /// Ordered, sealed acquisitions in the exact draft.
    async fn sources(&self, access: Authority, version: DraftVersion) -> NGResult<Vec<Source>>;

    /// Keyset page of frozen, locally persisted items. Never fetches from a real device.
    async fn versions(&self, access: Authority, query: HistoryQuery) -> NGResult<HistoryPage>;
    /// Compare one target with an immutable source.
    async fn inventory(
        &self,
        access: Authority,
        request: Request,
        budget: ByteBudget,
    ) -> NGResult<Summary>;
    /// Materialize an authenticated page from one sealed source.
    async fn entries(&self, access: Authority, request: PageRequest) -> NGResult<CandidatePage>;

    /// Read the normalized recipe for independent revalidation against its original assets.
    async fn engineering(
        &self,
        access: Authority,
        version: DraftVersion,
        origin: WorksheetOrigin,
        budget: &ByteBudget,
    ) -> NGResult<Option<Stored>>;
    /// Select a sealed comparison page using the exact owner, draft, review and category.
    async fn comparison(
        &self,
        access: Authority,
        query: ComparisonQuery,
    ) -> NGResult<ComparisonPage>;
    /// Read and compile an immutable candidate, including the writer and dependency proof.
    async fn prepare(
        &self,
        context: ReviewContext,
        budget: ByteBudget,
        project: Option<Project>,
    ) -> NGResult<Candidate>;
    /// Retain the bounded comparison and quote the net transfer in its writer transaction.
    async fn stage_review(
        &self,
        access: Authority,
        preview: Preview,
        history_bytes: usize,
    ) -> NGResult<Assessed<Preview>>;
    /// Recover the last valid preview, subject to version, authorization and expiry.
    async fn preview(&self, access: Authority, version: DraftVersion) -> NGResult<Preview>;

    /// Distinguish a committed operation from an unknown identifier with the same account.
    async fn receipt(&self, access: Authority, change_id: ChangeId) -> NGResult<Option<Receipt>>;
}

/// The retained byte reservation moves with the pages through write completion.
pub struct Document {
    /// Sealed fragments in deterministic order.
    pub pages: Vec<Fragment>,
    /// Process memory reservation, distinct from the writer's queue permit.
    pub credit: ByteLease,
}

impl Document {
    /// Actual heap and object size charged to the writer.
    pub fn bytes(&self) -> usize {
        self.pages.capacity() * size_of::<Fragment>()
            + self.pages.iter().map(|p| p.body.capacity()).sum::<usize>()
    }
}

impl Debug for Document {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Document")
            .field("pages", &self.pages.len())
            .field("bytes", &self.bytes())
            .finish()
    }
}

/// Exact normalized proposal retained under the caller's original byte budget.
pub struct Stored {
    /// Draft-specific reference.
    pub reference: MappingRef,
    /// Original, typed publication selection.
    pub request: String,
    /// Charged through deserialization and complete model validation.
    pub credit: ByteLease,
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

/// Complete validated input and its opaque, single-use writer projection.
/// The runtime can convert the models but cannot replace the SQL rows.
pub struct Candidate {
    /// Exact additional history bytes for this prepared topology.
    pub history_bytes: usize,
    /// Ordered proof requirements for final native conversion.
    pub feedback: Buffer<Requirement>,
    /// Exact result bound to the operator's confirmation.
    pub preview: Preview,
    /// Connection material parameters, independent of runtime conversion.
    pub material: ChannelInput,
    /// All retained and changed rows in deterministic order.
    pub topology: ChannelTopologyInput,
    /// Durable change that rechecks its own footprint before publication.
    pub writer: Box<dyn PreparedWrite>,
    /// Retained projection and conversion headroom through the last SQL consumer.
    pub credit: Shared<ByteLease>,
}

/// The checked submission consumed by the one installed topology writer.
pub struct Submission {
    /// Exact user confirmation, including reconnect footprint.
    pub confirmation: Confirmation,
    /// Digest checked for idempotent response recovery.
    pub intent_digest: IntentDigest,
    /// Original request deadline and supervisor cancellation.
    pub authority: ConfigurationCommitAuthority,
    /// Original request storage used to admit control-route reads.
    pub receiving: Shared<DataLease>,
    /// Original control-ledger capacity.
    pub control_capacity: ControlCapacity,
    /// Shared recording authority for the writer's durable IEC publication quota.
    pub publications: Arc<PublicationMeter>,
}

/// No alternate API or writer may install a reviewed topology.
#[async_trait]
pub trait PreparedWrite: Send + Sync {
    /// Return the committed desired revision only after its durable witness.
    async fn commit(self: Box<Self>, input: Submission) -> NGResult<u64>;
}
