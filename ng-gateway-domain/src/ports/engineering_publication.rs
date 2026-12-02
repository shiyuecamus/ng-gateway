//! Host publication operations and the installed engineering catalog.

use super::{engineering::EngineeringOutput, topology::ChannelTopologyInput};
use crate::{
    authentication::AuthenticatedPrincipal,
    domain::{
        configuration::{ConfigurationRevision, ConfigurationView},
        driver::DriverArtifactIdentity,
        engineering::{AssetInfo, AssetSource},
        engineering_publication::{
            EngineeringPublicationRecord, IedContractRecord, PublicationMapping,
            PublicationPreview, PublicationReceipt, PublicationRequest, PublishRequest,
            RemovedEngineeringEntity,
        },
        ied_contract::CapturedDeclarations,
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    web::input::RequestInput,
};
use async_trait::async_trait;
use ng_gateway_sdk::engineering::{AssetDigest, CapturedDeclarationProvenance};

/// Host publication authority; offline ingestion retains its separate connection-free port.
#[async_trait]
pub trait EngineeringPublication: Send + Sync + 'static {
    /// Ordinary topology edits make earlier declarations historical, not current.
    async fn current_contract(
        &self,
        channel_id: i32,
    ) -> NGResult<EngineeringOutput<Option<IedContractRecord>>>;
    async fn preview(
        &self,
        digest: AssetDigest,
        request: RequestInput<PublicationRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<PublicationPreview>>>;

    async fn publish(
        &self,
        digest: AssetDigest,
        request: RequestInput<PublishRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<PublicationReceipt>>;
}

/// Read durable engineering assets from the repository installed for this process.
#[async_trait]
pub trait EngineeringAssetReader: Send + Sync {
    /// Read and validate the exact immutable catalog record, if present.
    async fn get(&self, digest: AssetDigest) -> Result<Option<AssetInfo>, EngineeringError>;

    /// Enumerate in digest order within the original caller-approved startup bound.
    async fn list(&self, maximum: usize) -> Result<Vec<AssetInfo>, EngineeringError>;

    /// Read the durable asset count and byte charge from this catalog.
    async fn usage(&self) -> Result<(u64, u64), EngineeringError>;
}

/// Current publication evidence and its exact immutable originals.
#[async_trait]
pub trait EngineeringPublicationReader: Send + Sync {
    /// Read the current durable count and byte charge.
    async fn usage(&self) -> NGResult<(u64, u64)>;

    /// Read metadata only for the currently desired publication.
    async fn current(&self, channel_id: i32) -> NGResult<Option<EngineeringPublicationRecord>>;

    /// Read the current contract with the caller's materialization limit.
    async fn current_contract(
        &self,
        channel_id: i32,
        maximum_bytes: usize,
    ) -> NGResult<Option<IedContractRecord>>;

    /// Read the next bounded page of immutable originals from the selected revision.
    async fn activation_originals_page(
        &self,
        channel_id: i32,
        revision: u64,
        after: Option<AssetDigest>,
    ) -> NGResult<Vec<AssetDigest>>;
}

/// A bounded publication read used to review a compiled mapping outside SQLite.
pub trait PublicationSnapshot: Send {
    /// Derive the exact preview digest and surviving row identities from this read.
    fn review(
        self: Box<Self>,
        request: &PublicationRequest,
        mapping: &PublicationMapping,
        maximum: usize,
    ) -> NGResult<PublicationReview>;
}

/// The reviewed immutable inputs required by the original writer.
pub struct PublicationReview {
    /// Exact canonical digest used for the reviewed proposal.
    pub digest: AssetDigest,
    /// Native driver identity observed while reading the publication.
    pub identity: DriverArtifactIdentity,
    /// Original configuration witness for a replacement.
    pub configuration: Option<ConfigurationView>,
    /// Devices retained at their mapped ordinals.
    pub device_ids: Vec<Option<i32>>,
    /// Points retained at their mapped ordinals.
    pub point_ids: Vec<Option<i32>>,
    /// Persisted entities absent from the reviewed replacement.
    pub removed: Vec<RemovedEngineeringEntity>,
}

/// Why the original durable publication admission refused the proposal.
pub enum PublicationRefusal {
    /// The original record count is exhausted.
    Count,
    /// The original publication byte charge cannot fit.
    Bytes,
}

/// Host effects that must occur at defined points in the same SQLite writer.
pub trait PublicationRuntime: Send {
    /// Resolve the exact current loaded driver.
    fn driver_identity(&mut self, id: i32) -> NGResult<DriverArtifactIdentity>;

    /// Retain the runtime operation guard for a newly allocated channel identity.
    fn claim_channel(&mut self, id: i32) -> NGResult<()>;

    /// Validate the just-staged rows and attach the already prepared native resources.
    fn validate(&mut self, topology: ChannelTopologyInput) -> NGResult<i32>;

    /// Retire the uncommitted converted topology after a failed writer step.
    fn discard_validation(&mut self);

    /// Notify the original quota observer without introducing a separate counter.
    fn refuse_publication(&self, refusal: PublicationRefusal);

    /// Observe the original pre-commit cancellation fence.
    fn check_stopping(&self) -> NGResult<()>;

    /// Recheck the original admitted caller and retain its prepared activation before commit.
    fn ready_to_commit(&mut self, revision: u64) -> NGResult<()>;
}

/// Asset registration authorization evaluated by the engineering host.
pub struct CaptureWrite<'a> {
    /// The principal whose current session must match the writer.
    pub principal: &'a AuthenticatedPrincipal,
    /// The exact authorization revision accepted by the native and import checks.
    pub policy_revision: i64,
    /// Exact byte limit when the original source owns a live capture binding.
    pub declaration_max_bytes: Option<usize>,
}

/// Commit disposition controls whether the host can delete the durable file and reuse its meter.
pub enum AssetCommit {
    /// The catalog row is durable and the host can update its usage snapshot.
    Committed(AssetInfo),
    /// SQLite rolled back the catalog write, so the host may remove the orphan.
    RolledBack(NGError),
    /// The database could not confirm commit or rollback, so the host keeps the file.
    Uncertain(NGError),
}

/// Synchronous checks backed by the host's original lifetime, binding and capture codec.
pub trait CaptureWriteRuntime: Sync {
    /// Enforce the original cancellation, stopping and absolute deadline checks.
    fn check(&self) -> NGResult<()>;

    /// Revalidate the same installed actor, association and session if this is a native capture.
    fn check_binding(&self) -> NGResult<()>;

    /// Compare the existing capture codec's digest with the provenance in the staged asset.
    fn compare_declarations(
        &self,
        current: &CapturedDeclarations,
        expected: &CapturedDeclarationProvenance,
    ) -> NGResult<()>;
}

/// Short, owned SQLite transactions for capture declarations and durable source registration.
#[async_trait]
pub trait EngineeringCaptureStore: EngineeringPublicationReader {
    /// Capture the declarations at the exact desired revision before performing any native IO.
    async fn capture_declarations(
        &self,
        channel_id: i32,
        revision: ConfigurationRevision,
        maximum_bytes: usize,
    ) -> NGResult<CapturedDeclarations>;

    /// Revalidate an existing durable source without mutating its catalog row.
    async fn verify_existing(
        &self,
        source: &AssetSource,
        evidence: &CaptureWrite<'_>,
        runtime: &dyn CaptureWriteRuntime,
    ) -> NGResult<()>;

    /// Register a new original after its host-owned file is durable.
    async fn record_new(
        &self,
        info: &AssetInfo,
        evidence: &CaptureWrite<'_>,
        runtime: &dyn CaptureWriteRuntime,
    ) -> NGResult<AssetCommit>;
}
