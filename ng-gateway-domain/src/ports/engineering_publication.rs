//! Host publication operations and the installed engineering catalog.

use crate::{
    authentication::AuthenticatedPrincipal,
    domain::{
        commissioning::publication::ReviewDigest,
        configuration::ConfigurationView,
        driver::DriverArtifactIdentity,
        engineering::{AssetInfo, AssetSource},
        engineering_publication::{
            EngineeringPublicationRecord, IedContractRecord, PublicationMapping,
            PublicationRequest, RemovedEngineeringEntity,
        },
        ied_contract::CapturedDeclarations,
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    settings::EngineeringPublicationQuotaLimits,
};
use async_trait::async_trait;
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_sdk::engineering::{AssetDigest, CapturedDeclarationProvenance};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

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
    /// Canonical acquisition and IED declaration witness, independent of placement.
    pub binding: [u8; 32],
    /// Exact canonical digest used for the reviewed proposal.
    pub digest: ReviewDigest,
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

/// One writer-side quota and one set of refusal counters across all IEC publication paths.
pub struct PublicationMeter {
    pub limits: EngineeringPublicationQuotaLimits,
    pub count: AtomicU64,
    pub bytes: AtomicU64,
}

impl PublicationMeter {
    /// Count an actual refusal without changing the original installation quota.
    pub fn refuse(&self, refusal: PublicationRefusal) {
        let counter = match refusal {
            PublicationRefusal::Count => &self.count,
            PublicationRefusal::Bytes => &self.bytes,
        };
        let _updated = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            Some(count.saturating_add(1))
        });
    }
}

/// Why the original durable publication admission refused the proposal.
pub enum PublicationRefusal {
    /// The original record count is exhausted.
    Count,
    /// The original publication byte charge cannot fit.
    Bytes,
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

/// Authority to retain a completed, isolated acquisition. A database worker cannot issue IO.
pub trait CaptureBinding: Send + Sync {
    /// Reject a retired session or a replaced native artifact during the original writer transaction.
    fn check_runtime(&self) -> NGResult<()>;
}

/// Only the original clock, stop signal and native binding are needed during the durability boundary.
#[derive(Clone)]
pub struct CaptureCommitFence {
    pub stopping: Arc<AtomicBool>,
    pub cancelled: CancellationToken,
    pub deadline: Instant,
    pub binding: Option<Arc<dyn CaptureBinding>>,
}

impl CaptureCommitFence {
    pub fn check(&self) -> NGResult<()> {
        if self.stopping.load(Ordering::Acquire) || self.cancelled.is_cancelled() {
            return Err(EngineeringError::Stopping.into());
        }
        if Instant::now() >= self.deadline {
            return Err(EngineeringError::Deadline.into());
        }
        if let Some(binding) = &self.binding {
            binding.check_runtime()?;
        }
        Ok(())
    }
}

/// Synchronous checks backed by the host's original lifetime, binding and capture codec.
pub trait CaptureWriteRuntime: Sync {
    /// Capture the narrow recheckable authority for the SQL worker.
    fn fence(&self) -> CaptureCommitFence;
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
        info: AssetInfo,
        evidence: &CaptureWrite<'_>,
        runtime: &dyn CaptureWriteRuntime,
    ) -> NGResult<AssetCommit>;
}
