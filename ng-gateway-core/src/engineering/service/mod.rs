//! Owned offline ingestion jobs; complete validation precedes durable publication.

use super::{
    assets::Assets,
    browse::Browser,
    capture::{self, CaptureJob},
    comparison::{Comparer, Sources as ComparisonSources},
    goose::{Input as GooseInput, NamespaceOriginal, Planner as GoosePlanner},
    input::{diagnostic, Source},
    mapping::Mapper,
    quota_meter::{EngineeringJobQuota, EngineeringPermit, EngineeringQuotaMeter, Lane},
    validator::{Dialect, SchemaValidator},
};
use crate::configuration::{publication::PreparedPublication, ConfigurationCoordinator};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use ng_engineering_iec61850::{mms_replay, nsd_input::NamespaceFacts};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    domain::{
        engineering::{
            AssetInfo, AssetPreview, AssetSource, BrowsePage, BrowseRequest, CaptureRequest,
            ComparisonPage, ComparisonRequest, EngineeringOriginal, EngineeringStatus,
            MappingPreview, MappingRequest,
        },
        engineering_goose::{SourcePlan, SourceRequest},
        engineering_publication::{IedContractRecord, PublicationRequest},
        ied_contract::CapturedDeclarations,
        resource_quota::{
            engineering_admission::EngineeringAdmissionQuotaSnapshot,
            engineering_validator::EngineeringValidatorQuotaSnapshot, QuotaAmount, QuotaUsage,
        },
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::{
        capability::{Capabilities, CapabilityBinding},
        engineering::{Engineering, EngineeringBodyReservation, EngineeringOutput},
        engineering_publication::{
            AssetCommit, CaptureWrite, CaptureWriteRuntime, EngineeringAssetReader,
            EngineeringCaptureStore,
        },
    },
    settings::{EngineeringAssetQuotaLimits, EngineeringSettings},
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingWork},
        output::Buffer as OutputBuffer,
        task::TaskSet,
        ByteBudget, ByteLease,
    },
    allocation::BackingOwner,
};
use ng_gateway_sdk::{
    engineering::{
        declarations::{IedContract, MAX_CONTRACT_BYTES},
        model_input::{ModelBounds, ModelInput},
        AssetDigest, CapturedDeclarationProvenance, Compiled, DeclarationSource, Original,
        ReadContext,
    },
    error::{DriverError, DriverResult},
    ffi::abi::{NgNsdParseLimits, NgSclParseLimits},
};
use ng_proto_iec61850::{engineering::Model, nsd, scl::Limits};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::Duration,
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{oneshot, Mutex, Semaphore},
    time::{timeout_at, Instant},
};
use tokio_util::{context::TokioContext, sync::CancellationToken};
use tracing::debug;

/// One logical job keeps its original HTTP input before releasing its count slot.
struct JobAuthority {
    _input: Option<InputRetention>,
    _permit: EngineeringPermit,
}

/// Sequential native stages transfer this authority instead of leaving it in a waiter.
struct Job {
    authority: Option<JobAuthority>,
}

/// Unaccepted work drops its captures before data reservations and logical authority.
struct NativeJob<F, R> {
    work: F,
    retained: R,
    authority: Option<JobAuthority>,
}

/// Parsed source data retires before the compiled model reservation which also covers it.
struct SourceOwner {
    source: Source,
    _model: Option<Arc<dyn ng_gateway_sdk::engineering::Graph>>,
    // NSD construction credit remains with its source until that source is destroyed.
    _source_admission: Option<EngineeringPermit>,
}

impl AsRef<Source> for SourceOwner {
    fn as_ref(&self) -> &Source {
        &self.source
    }
}

impl<F, R> NativeJob<F, R> {
    /// Borrow retained resources during execution and return the entire result without flattening.
    fn run<T>(self) -> (T, R, Option<JobAuthority>)
    where
        F: FnOnce(&mut R) -> T,
    {
        // Local declaration order also keeps authority last during unwinding.
        let Self {
            authority,
            mut retained,
            work,
        } = self;
        let value = work(&mut retained);
        (value, retained, authority)
    }
}

impl Job {
    /// Acquire the existing service count; the supplied retention is never replaced by a new domain.
    fn admit(
        jobs: &EngineeringJobQuota,
        input: Option<InputRetention>,
    ) -> Result<Self, EngineeringError> {
        let permit = jobs
            .reserve()
            .ok_or(EngineeringError::Capacity("owned engineering jobs"))?;
        Ok(Self {
            authority: Some(JobAuthority {
                _input: input,
                _permit: permit,
            }),
        })
    }

    /// Keep callback data, explicit reservations and job authority in the real native owner.
    /// Cleanup deliberately inherits its caller's checks; no new deadline or cancellation fence is added here.
    fn blocking<'a, F, R, T>(
        &'a mut self,
        runtime: &'a Handle,
        original: &'a ByteBudget,
        retained: R,
        work: F,
    ) -> impl Future<Output = Result<(T, R), EngineeringError>> + Send + 'a
    where
        F: FnOnce(&mut R) -> T + Send + 'static,
        R: Send + 'static,
        T: Send + 'static,
    {
        // A never-polled future must also destroy work captures before reservations.
        let mut packet = NativeJob {
            work,
            retained,
            authority: None,
        };
        async move {
            packet.authority = Some(self.authority.take().ok_or(EngineeringError::Integrity(
                "engineering job authority is absent",
            ))?);
            let (work, result) = BlockingWork::new(original, move || move || Ok(packet.run()))
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::OutOfMemory {
                        EngineeringError::Capacity("engineering native data storage")
                    } else {
                        EngineeringError::io("prepare engineering native data", error)
                    }
                })?;
            let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
            let native = PreparedBlockingTask::new(runtime, move || job.run_to_completion())
                .try_spawn()
                .map_err(|(error, refused)| {
                    drop(refused);
                    EngineeringError::io("submit engineering native work", error)
                })?;
            native
                .await
                .map_err(|error| EngineeringError::Task(error.to_string()))?;
            completed.finish();
            let (value, retained, authority) = result
                .await
                .map_err(|error| EngineeringError::io("receive engineering native data", error))?;
            self.authority = authority;
            Ok((value, retained))
        }
    }
}

/// Retained encoded payload capacity remains reserved until its final data alias.
struct PageReservation {
    permit: EngineeringPermit,
    capacity: usize,
}
impl PageReservation {
    fn pool_capacity(payload: usize, jobs: usize) -> Result<usize, EngineeringError> {
        payload
            .checked_mul(jobs)
            .filter(|bytes| *bytes <= Semaphore::MAX_PERMITS)
            .ok_or(EngineeringError::Capacity(
                "retained output pool layout overflow",
            ))
    }
    fn new(
        outputs: &Arc<Semaphore>,
        capacity: usize,
        resource: &'static str,
    ) -> Result<Self, EngineeringError> {
        let total = u32::try_from(capacity)
            .ok()
            .ok_or(EngineeringError::Capacity(resource))?;
        let permit = Arc::clone(outputs)
            .try_acquire_many_owned(total)
            .map_err(|_| EngineeringError::Capacity(resource))?;
        Ok(Self {
            permit: EngineeringPermit::unobserved(permit),
            capacity,
        })
    }

    /// Acquire the original permit and report its measured charge through final response ownership.
    fn observed(
        meter: &Arc<EngineeringQuotaMeter>,
        pool: &Arc<Semaphore>,
        lane: Lane,
        capacity: usize,
        resource: &'static str,
    ) -> Result<Self, EngineeringError> {
        let count = u32::try_from(capacity).map_err(|_| EngineeringError::Capacity(resource))?;
        let permit = meter
            .reserve(pool, lane, count)
            .ok_or(EngineeringError::Capacity(resource))?;
        Ok(Self { permit, capacity })
    }
}
impl EngineeringBodyReservation for PageReservation {
    fn capacity(&self) -> usize {
        self.capacity
    }
    fn into_body(mut self: Box<Self>, bytes: OutputBuffer) -> NGResult<Bytes> {
        let retained = bytes.as_ref().len();
        let excess =
            self.permit
                .num_permits()
                .checked_sub(retained)
                .ok_or(EngineeringError::Capacity(
                    "encoded engineering response bytes",
                ))?;
        let released = self.permit.split(excess).ok_or_else(|| {
            NGError::InvalidStateError("engineering output reservation cannot be split".into())
        })?;
        drop(released);
        Ok(Bytes::from_owner(BackingOwner::new(bytes, self.permit)))
    }
}

/// Per-entry tick is cache recency only, never a protocol/source clock.
struct CacheEntry {
    /// Exact validated provenance is bounded by the source contract and cache entry count.
    source: ng_gateway_domain::domain::engineering::AssetSource,
    /// Shared immutable graph holds its own model reservation.
    graph: Arc<dyn ng_gateway_sdk::engineering::Graph>,
    /// Monotonic local cache ordering.
    tick: u64,
}

/// One synchronized cache controls recency and eviction before allocation admission.
#[derive(Default)]
struct Cache {
    /// Typed digest IDs are copied by value.
    entries: BTreeMap<AssetDigest, CacheEntry>,
    /// Saturation falls back to deterministic digest ordering.
    tick: u64,
    peak_entries: usize,
    evictions: u64,
}

impl Cache {
    fn evict_oldest(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.tick)
            .map(|(digest, _)| *digest);
        if let Some(oldest) = oldest {
            self.entries.remove(&oldest);
            self.evictions = self.evictions.saturating_add(1);
            true
        } else {
            false
        }
    }
}

/// One actual public operation, retained by its host worker after HTTP cancellation.
enum Work {
    /// Supporting documents share storage and ownership but never enter model compilation.
    Document {
        /// Exact bytes, already bounded before worker submission.
        bytes: Vec<u8>,
        /// Host-authenticated importer attribution.
        principal: AuthenticatedPrincipal,
    },
    /// Bounded metadata lookup for any committed source role.
    Info {
        /// Content identity is copied by value.
        digest: AssetDigest,
    },
    /// Detail-only current association declaration, sharing bounded output ownership.
    Contract {
        channel_id: i32,
    },
    /// Recovery checks immutable originals without reconstructing the compiled topology.
    VerifyPublication {
        channel_id: i32,
        revision: u64,
    },
    /// Upload validated source bytes and persist importer evidence.
    Import {
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    },
    /// Explicit namespace ingestion cannot be selected by sniffing supporting documents.
    Nsd {
        role: ng_gateway_sdk::engineering::NsdRole,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    },
    Comparison(ComparisonRequest),
    /// Both actual source roles and every complete type are required before returning a plan.
    GooseSource(SourceRequest),
    Capture {
        request: CaptureRequest,
        principal: AuthenticatedPrincipal,
        capabilities: Arc<dyn Capabilities>,
    },
    /// Select servers from one digest-bound immutable graph.
    Preview {
        digest: AssetDigest,
        offset: usize,
        limit: usize,
    },
    /// Download unchanged source bytes, with retained admission ownership.
    Original {
        digest: AssetDigest,
        max_bytes: usize,
    },
    /// Verify a committed original before admitting it to its native parser.
    ModelInput {
        digest: AssetDigest,
        max_bytes: usize,
        max_model_bytes: usize,
    },
    /// Exercise the host management model cache through its original worker.
    #[cfg(test)]
    InspectModel {
        digest: AssetDigest,
        max_bytes: usize,
        max_model_bytes: usize,
    },
    /// Native synchronous compilation shares this owner's CPU and retained model admission.
    Compilation(Box<dyn ng_gateway_sdk::engineering::Compilation>),
    /// Digest-bound read-only metadata traversal.
    Browse {
        digest: AssetDigest,
        request: BrowseRequest,
    },
    /// Complete semantic selection, without publication or live IO.
    Mapping {
        digest: AssetDigest,
        request: MappingRequest,
    },
    /// Publication preparation uses this owner's admitted and joined lanes.
    Publication {
        digest: AssetDigest,
        request: Box<PublicationRequest>,
        coordinator: Arc<ConfigurationCoordinator>,
    },
}

struct SourceCommit<'a> {
    binding: Option<&'a dyn CapabilityBinding>,
    principal: &'a AuthenticatedPrincipal,
    policy_revision: i64,
}

struct AssetCommitRuntime<'a> {
    service: &'a EngineeringService,
    binding: Option<&'a dyn CapabilityBinding>,
    cancelled: &'a CancellationToken,
    deadline: Instant,
}

impl CaptureWriteRuntime for AssetCommitRuntime<'_> {
    fn check(&self) -> NGResult<()> {
        self.service
            .check(self.cancelled, self.deadline)
            .map_err(Into::into)
    }

    fn check_binding(&self) -> NGResult<()> {
        if let Some(binding) = self.binding {
            binding.check_runtime()?;
        }
        Ok(())
    }

    fn compare_declarations(
        &self,
        current: &CapturedDeclarations,
        expected: &CapturedDeclarationProvenance,
    ) -> NGResult<()> {
        if CapturedDeclarationProvenance::try_from(capture::DeclarationFacts(current))? != *expected
        {
            return Err(NGError::ConfigurationConflict(
                "captured documentary declarations changed before source commit".into(),
            ));
        }
        Ok(())
    }
}

/// Typed host response, with no dynamic protocol-driver factory dependency.
enum Reply {
    #[cfg(test)]
    InspectedModel(InspectedModel),
    /// Preserve native compiler errors independently of host storage/task failures.
    Compilation(
        ng_gateway_sdk::error::DriverResult<Arc<ng_gateway_sdk::engineering::CompilationOutput>>,
    ),
    /// Committed metadata is independent of a compiled model.
    Info(AssetInfo),
    Contract(Box<EngineeringOutput<Option<IedContractRecord>>>),
    VerifiedPublication,
    Import(AssetInfo),
    Preview(EngineeringOutput<AssetPreview>),
    Original(EngineeringOriginal),
    ModelInput(ModelInput),
    Browse(EngineeringOutput<BrowsePage>),
    Comparison(Box<EngineeringOutput<ComparisonPage>>),
    GooseSource(Box<EngineeringOutput<SourcePlan>>),
    Mapping(EngineeringOutput<MappingPreview>),
    Publication(Box<PreparedPublication>),
}

/// Host service owns every job, external validator and catalog/file publication fence.
pub struct EngineeringService {
    /// A weak self-reference lets the trait boundary retain actual owned jobs.
    owner: Weak<Self>,
    /// Explicit host runtime outlives the HTTP executor.
    runtime: Handle,
    /// The same original process domain retained by its actual native consumers.
    original: ByteBudget,
    /// Immutable asset reads use the same installed repository as capture writes.
    asset_reader: Arc<dyn EngineeringAssetReader>,
    capture_store: Arc<dyn EngineeringCaptureStore>,
    /// Actual runtime-bound observation port is installed once after southward ownership exists.
    capabilities: std::sync::OnceLock<Arc<dyn Capabilities>>,
    /// Import authorization is available independently of the optional live discovery port.
    authentication: Arc<dyn AuthenticationAuthority>,
    /// Full startup resource policy.
    settings: EngineeringSettings,
    /// Store failure disables ingestion without creating a fake successful asset.
    assets: Option<Arc<Assets>>,
    /// Validator failure remains visible while other gateway components run.
    validator: Option<Arc<SchemaValidator>>,
    /// Bounded actual startup failure diagnostic.
    unavailable_reason: Option<String>,
    /// Owned request/output count admission.
    jobs: EngineeringJobQuota,
    /// Exact original job and model reservations through native work and graph ownership.
    quota: Arc<EngineeringQuotaMeter>,
    /// Logical allocation admission for all parsed/cached graphs.
    models: Arc<Semaphore>,
    /// Download buffers have an independent byte budget through the last Bytes clone.
    outputs: Arc<Semaphore>,
    /// Paged metadata stays admitted through uncollected replies and transport bodies.
    page_outputs: Arc<Semaphore>,
    /// Complete proposal admission lives through the last transport body owner.
    mapping_outputs: Arc<Semaphore>,
    /// Complete source-type construction remains charged until its blocking worker joins.
    source_scratch: Arc<Semaphore>,
    /// Complete source-plan DTOs/bodies retain their independent byte reservation.
    source_outputs: Arc<Semaphore>,
    /// Prior topology materialization is independently admitted from compiled output.
    publication_snapshots: Arc<Semaphore>,
    /// Downloads retain output capacity for every previously admitted original.
    max_original_output_bytes: usize,
    /// Immutable model cache; synchronous guards never cross an await.
    cache: StdMutex<Cache>,
    /// Serializes file-before-catalog publication and quota observations.
    publication: Arc<Mutex<()>>,
    /// Keeps worker owners joinable even after a caller stops waiting.
    tasks: Mutex<TaskSet<()>>,
    /// Fences new work before shutdown cancellation.
    stopping: AtomicBool,
    /// All owned workers inherit cancellation from this root.
    stopped: CancellationToken,
}

impl EngineeringService {
    /// Assemble real availability before accepting HTTP imports; no driver is loaded.
    pub(crate) async fn new(
        settings: EngineeringSettings,
        asset_reader: Arc<dyn EngineeringAssetReader>,
        capture_store: Arc<dyn EngineeringCaptureStore>,
        runtime: Handle,
        authentication: Arc<dyn AuthenticationAuthority>,
        original: ByteBudget,
    ) -> NGResult<Arc<Self>> {
        settings.validate()?;
        // One bounded CPU/native tier and one postcompile publication-completion tier
        // share these actual handles; their existing count/byte admissions remain unchanged.
        let task_capacity = settings
            .max_jobs
            .checked_mul(2)
            .ok_or(EngineeringError::Capacity(
                "engineering task registry layout",
            ))?;
        let tasks = TaskSet::new(&original, task_capacity)
            .map_err(|_| EngineeringError::Capacity("engineering task registry"))?;
        let catalog = asset_reader
            .list(EngineeringAssetQuotaLimits::MAX_ASSETS)
            .await?;
        let durable_usage = catalog
            .iter()
            .try_fold(0u64, |sum, asset| sum.checked_add(asset.size_bytes))
            .map(|bytes| (catalog.len() as u64, bytes));
        let largest_retained = catalog
            .iter()
            .map(|asset| asset.size_bytes)
            .max()
            .unwrap_or(0)
            .min(EngineeringAssetQuotaLimits::MAX_INPUT_BYTES as u64);
        let max_original_output_bytes = settings.max_input_bytes.max(largest_retained as usize);
        let store_settings = settings.clone();
        // Startup has exactly one filesystem initializer; no unbounded blocking pool.
        let store =
            PreparedBlockingTask::new(&runtime, move || Assets::open(store_settings, &catalog))
                .try_spawn()
                .map_err(|(error, refused)| {
                    drop(refused);
                    EngineeringError::io("submit engineering startup", error)
                })?
                .await
                .map_err(|error| EngineeringError::Task(error.to_string()))?;
        let quota = Arc::new(EngineeringQuotaMeter::new());
        let (assets, validator, unavailable_reason) = match store {
            Ok(store) => {
                let assets = Arc::new(store);
                let validator_settings = settings.clone();
                let directory = assets.directory().to_path_buf();
                let validator_quota = Arc::clone(&quota);
                let initialized = PreparedBlockingTask::new(&runtime, move || {
                    SchemaValidator::new(validator_settings, &directory, validator_quota)
                })
                .try_spawn()
                .map_err(|(error, refused)| {
                    drop(refused);
                    EngineeringError::io("submit validator startup", error)
                })?
                .await
                .map_err(|error| EngineeringError::Task(error.to_string()))?;
                match initialized {
                    Ok(validator) => match validator.probe(&CancellationToken::new()).await {
                        Ok(()) => (Some(assets), Some(Arc::new(validator)), None),
                        Err(error) => (
                            Some(assets),
                            None,
                            Some(diagnostic(&error.to_string(), 4096)),
                        ),
                    },
                    Err(error) => (
                        Some(assets),
                        None,
                        Some(diagnostic(&error.to_string(), 4096)),
                    ),
                }
            }
            Err(error) => (None, None, Some(diagnostic(&error.to_string(), 4096))),
        };
        let output_bytes =
            PageReservation::pool_capacity(max_original_output_bytes, settings.max_jobs)?;
        let page_output_bytes =
            PageReservation::pool_capacity(settings.max_browse_bytes, settings.max_jobs)?;
        let mapping_output_bytes =
            PageReservation::pool_capacity(settings.max_mapping_bytes, settings.max_jobs)?;
        let source_output_bytes =
            PageReservation::pool_capacity(settings.max_source_bytes, settings.max_jobs)?;
        if let Some((count, bytes)) = durable_usage {
            quota.observe_assets(count, bytes);
        }
        Ok(Arc::new_cyclic(|owner| Self {
            owner: owner.clone(),
            runtime,
            original,
            asset_reader,
            capture_store,
            capabilities: std::sync::OnceLock::new(),
            authentication,
            jobs: EngineeringJobQuota::new(settings.max_jobs, &quota),
            quota,
            models: Arc::new(Semaphore::new(settings.model_pool_bytes)),
            outputs: Arc::new(Semaphore::new(output_bytes)),
            page_outputs: Arc::new(Semaphore::new(page_output_bytes)),
            mapping_outputs: Arc::new(Semaphore::new(mapping_output_bytes)),
            source_scratch: Arc::new(Semaphore::new(
                settings.max_source_bytes * settings.max_jobs,
            )),
            source_outputs: Arc::new(Semaphore::new(source_output_bytes)),
            publication_snapshots: Arc::new(Semaphore::new(
                settings.max_mapping_bytes * settings.max_jobs,
            )),
            max_original_output_bytes,
            settings,
            assets,
            validator,
            unavailable_reason,
            cache: StdMutex::new(Cache::default()),
            publication: Arc::new(Mutex::new(())),
            tasks: Mutex::new(tasks),
            stopping: AtomicBool::new(false),
            stopped: CancellationToken::new(),
        }))
    }

    /// Fence, cancel and join every job; a dropped shutdown waiter retains this owner.
    pub async fn shutdown(&self) -> NGResult<()> {
        self.stopping.store(true, Ordering::Release);
        self.stopped.cancel();
        let mut tasks = self.tasks.lock().await;
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        tasks.close().map_err(|_| EngineeringError::Stopping)?;
        // Pre-registration submitters need this mutex to observe stopping and return their slots.
        drop(tasks);
        let count = u32::try_from(self.settings.max_jobs)
            .map_err(|_| EngineeringError::Integrity("validated engineering job count overflow"))?;
        let drained = Arc::clone(&self.jobs.semaphore)
            .acquire_many_owned(count)
            .await
            .map_err(|_| EngineeringError::Stopping)?;
        self.cache
            .lock()
            .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?
            .entries
            .clear();
        drop(drained);
        match failure {
            Some(error) => Err(EngineeringError::Task(error.to_string()).into()),
            None => Ok(()),
        }
    }

    /// Observe real retained slots and model byte reservations without starting an engineering job.
    pub(crate) fn quota_snapshot(&self) -> NGResult<EngineeringAdmissionQuotaSnapshot> {
        let counts = self.quota.snapshot();
        let cache = self.cache.lock().map_err(|_| NGError::ServiceUnavailable)?;
        let mapping_pool = PageReservation::pool_capacity(
            self.settings.max_mapping_bytes,
            self.settings.max_jobs,
        )?;
        let asset_usage = counts
            .stored_assets
            .sample(self.settings.max_assets, self.settings.max_asset_bytes);
        Ok(EngineeringAdmissionQuotaSnapshot {
            owner_id: self.quota.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: std::time::SystemTime::now().into(),
            accepting: !self.stopping.load(Ordering::Acquire),
            jobs: counts.jobs.usage(self.settings.max_jobs),
            cached_models: QuotaUsage {
                limit: self.settings.max_cached_models.into(),
                used: cache.entries.len().into(),
                peak: cache.peak_entries.into(),
                available: self
                    .settings
                    .max_cached_models
                    .saturating_sub(cache.entries.len())
                    .into(),
            },
            model_bytes: counts.model_bytes.usage(self.settings.model_pool_bytes),
            max_model_bytes: self.settings.max_model_bytes.into(),
            max_source_work: self.settings.max_source_work.into(),
            max_source_bytes: self.settings.max_source_bytes.into(),
            cache_evictions: QuotaAmount(cache.evictions),
            refused_jobs: QuotaAmount(counts.refused_jobs),
            refused_model_pool: QuotaAmount(counts.refused_model_pool),
            refused_model_envelope: QuotaAmount(counts.refused_model_envelope),
            refused_nsd_source_work: QuotaAmount(counts.refused_nsd_source_work),
            max_preview_page: self.settings.max_preview_page.into(),
            max_browse_bytes: self.settings.max_browse_bytes.into(),
            page_output_bytes: counts
                .page_output_bytes
                .usage(PageReservation::pool_capacity(
                    self.settings.max_browse_bytes,
                    self.settings.max_jobs,
                )?),
            refused_page_output_bytes: QuotaAmount(counts.refused_page_output_bytes),
            refused_page_items: QuotaAmount(counts.refused_page_items),
            max_mapping_points: self.settings.max_mapping_points.into(),
            max_mapping_bytes: self.settings.max_mapping_bytes.into(),
            mapping_output_bytes: counts.mapping_output_bytes.usage(mapping_pool),
            publication_snapshot_bytes: counts.publication_snapshot_bytes.usage(mapping_pool),
            refused_mapping_items: QuotaAmount(counts.refused_mapping_items),
            refused_mapping_output: QuotaAmount(counts.refused_mapping_output),
            refused_publication_snapshot: QuotaAmount(counts.refused_publication_snapshot),
            max_input_bytes: self.settings.max_input_bytes.into(),
            max_assets: self.settings.max_assets.into(),
            max_asset_bytes: QuotaAmount(self.settings.max_asset_bytes),
            asset_store_available: self.assets.is_some() && !self.stopping.load(Ordering::Acquire),
            stored_assets: asset_usage.map(|(count, _)| count),
            stored_asset_bytes: asset_usage.map(|(_, bytes)| bytes),
            refused_asset_file_size: QuotaAmount(counts.refused_asset_file_size),
            refused_asset_count: QuotaAmount(counts.refused_asset_count),
            refused_asset_bytes: QuotaAmount(counts.refused_asset_bytes),
            max_comparison_items: self.settings.max_comparison_items.into(),
            max_comparison_bytes: self.settings.max_comparison_bytes.into(),
            max_comparison_work: self.settings.max_comparison_work.into(),
            refused_comparison_descriptors: QuotaAmount(counts.refused_comparison_descriptors),
            refused_comparison_scratch: QuotaAmount(counts.refused_comparison_scratch),
            refused_comparison_work: QuotaAmount(counts.refused_comparison_work),
        })
    }

    pub(crate) fn bind_capabilities(&self, capabilities: Arc<dyn Capabilities>) -> NGResult<()> {
        self.capabilities.set(capabilities).map_err(|_| {
            NGError::InvalidStateError("engineering observation port is already installed".into())
        })
    }

    /// Keep the recovery witness available even when the native boot probe failed.
    pub(crate) fn validator_quota_snapshot(&self) -> EngineeringValidatorQuotaSnapshot {
        let counts = self.quota.snapshot();
        let accepting = !self.stopping.load(Ordering::Acquire);
        EngineeringValidatorQuotaSnapshot {
            owner_id: self.quota.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: std::time::SystemTime::now().into(),
            accepting,
            validator_ready: accepting && self.validator.is_some(),
            request_timeout_ms: QuotaAmount(self.settings.request_timeout_ms),
            validator_timeout_ms: QuotaAmount(self.settings.validator_timeout_ms),
            max_diagnostic_bytes: self.settings.max_diagnostic_bytes.into(),
            validator_heap_bytes: QuotaAmount(self.settings.validator_heap_bytes),
            #[cfg(target_os = "linux")]
            validator_address_space_bytes: QuotaAmount(self.settings.validator_address_space_bytes),
            #[cfg(not(target_os = "linux"))]
            validator_address_space_bytes: None,
            refused_validator_heap: QuotaAmount(counts.refused_validator_heap),
            refused_validator_native_memory: QuotaAmount(counts.refused_validator_native_memory),
            refused_validator_diagnostics: QuotaAmount(counts.refused_validator_diagnostics),
            refused_validator_deadlines: QuotaAmount(counts.refused_validator_deadlines),
        }
    }

    async fn authorize_import(
        &self,
        principal: &AuthenticatedPrincipal,
    ) -> NGResult<ng_gateway_domain::authentication::AuthorizationDecision> {
        let decision = self
            .authentication
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &Permission::Any(vec![
                    Permission::AnyRole(vec![
                        ng_gateway_domain::rbac::SYSTEM_ADMIN_ROLE_CODE.into()
                    ]),
                    Permission::Scope("engineering:write".into()),
                ]),
            )
            .await?;
        if !decision.allowed || decision.credential_generation != principal.credential_generation {
            return Err(ng_gateway_domain::error::auth::AuthError::Forbidden.into());
        }
        Ok(decision)
    }

    /// Publication observers share offline job ownership and cannot detach compilation.
    pub(crate) async fn prepare_publication(
        &self,
        digest: AssetDigest,
        request: RequestInput<PublicationRequest>,
        coordinator: Arc<ConfigurationCoordinator>,
    ) -> RequestInput<NGResult<PreparedPublication>> {
        let request = match request.boxed().transpose() {
            Ok(request) => request,
            Err(error) => {
                return error
                    .map(|_| Err(EngineeringError::Capacity("publication request backing").into()))
            }
        };
        self.submit_input(
            request.map(|request| Work::Publication {
                digest,
                request,
                coordinator,
            }),
            None,
        )
        .await
        .map(|reply| match reply? {
            Reply::Publication(proposal) => Ok(*proposal),
            _ => Err(NGError::InvalidStateError(
                "engineering publication reply kind mismatch".into(),
            )),
        })
    }

    /// Current-contract reads retain page admission through their encoded HTTP body.
    pub(crate) async fn current_contract(
        &self,
        channel_id: i32,
    ) -> NGResult<EngineeringOutput<Option<IedContractRecord>>> {
        match self.submit(Work::Contract { channel_id }, None).await? {
            Reply::Contract(record) => Ok(*record),
            _ => Err(NGError::InvalidStateError(
                "IED contract reply kind mismatch".into(),
            )),
        }
    }

    /// Recheck the committed source and references in the existing admitted worker.
    pub(crate) async fn verify_publication_originals(
        &self,
        channel_id: i32,
        revision: u64,
        deadline: std::time::Instant,
    ) -> NGResult<()> {
        match self
            .submit(
                Work::VerifyPublication {
                    channel_id,
                    revision,
                },
                Some(Instant::from_std(deadline)),
            )
            .await?
        {
            Reply::VerifiedPublication => Ok(()),
            _ => Err(NGError::InvalidStateError(
                "engineering publication verification reply kind mismatch".into(),
            )),
        }
    }

    /// Reclaim actual completed handles before one task factory; never retry allocation.
    /// A nested material read can coexist with its bounded postcompile completion task.
    async fn prepare_task_slot(&self, tasks: &mut TaskSet<()>, deadline: Instant) -> NGResult<()> {
        while let Some(result) = tasks.try_join_next() {
            result.map_err(|error| EngineeringError::Task(error.to_string()))?;
        }
        let capacity = self
            .settings
            .max_jobs
            .checked_mul(2)
            .ok_or(EngineeringError::Capacity(
                "engineering task registry layout",
            ))?;
        while tasks.len() >= capacity {
            let result = timeout_at(deadline, tasks.join_next())
                .await
                .map_err(|_| EngineeringError::Deadline)?
                .ok_or(EngineeringError::Stopping)?;
            result.map_err(|error| EngineeringError::Task(error.to_string()))?;
        }
        self.check(&self.stopped, deadline).map_err(NGError::from)
    }

    /// Submit into an owned task, then bound the caller's observation lifetime separately.
    async fn submit(&self, work: Work, requested_deadline: Option<Instant>) -> NGResult<Reply> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(EngineeringError::Stopping.into());
        }
        let job = Job::admit(&self.jobs, None)?;
        let configured_deadline =
            Instant::now() + Duration::from_millis(self.settings.request_timeout_ms);
        let deadline = requested_deadline.map_or(configured_deadline, |deadline| {
            deadline.min(configured_deadline)
        });
        self.check(&self.stopped, deadline)?;
        let cancelled = self.stopped.child_token();
        let (send, receive) = oneshot::channel();
        {
            let mut tasks = self.tasks.lock().await;
            self.prepare_task_slot(&mut tasks, deadline).await?;
            if self.stopping.load(Ordering::Acquire) {
                return Err(EngineeringError::Stopping.into());
            }
            let service = self.owner.upgrade().ok_or(EngineeringError::Stopping)?;
            let job_cancel = cancelled.clone();
            tasks
                .try_spawn_on(&self.runtime, move || async move {
                    let result = service.run(work, job, &job_cancel, deadline).await;
                    if send.send(result).is_err() {
                        debug!("engineering worker completed after its caller disconnected");
                    }
                })
                .map_err(|_| EngineeringError::Capacity("engineering task metadata"))?;
        }
        let waiter = CallerWait { cancelled };
        let result = timeout_at(deadline, receive).await;
        drop(waiter);
        match result {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(EngineeringError::Task(error.to_string()).into()),
            Err(_) => Err(EngineeringError::Deadline.into()),
        }
    }

    /// HTTP input and both outcomes stay inside the actual worker through every native join.
    async fn submit_input(
        &self,
        input: RequestInput<Work>,
        requested: Option<Instant>,
    ) -> RequestInput<NGResult<Reply>> {
        let failed = input.context();
        let prepared = (|| {
            if !input
                .origin()
                .allocation_budget()
                .is_same_domain(&self.original)
                || input.check().is_err()
            {
                return Err(EngineeringError::Stopping.into());
            }
            let configured = input
                .origin()
                .received_at()
                .checked_add(Duration::from_millis(self.settings.request_timeout_ms))
                .ok_or(EngineeringError::Deadline)?;
            let deadline = Instant::from_std(
                input
                    .origin()
                    .deadline()
                    .map_or(configured, |resource| resource.min(configured)),
            );
            let deadline = requested.map_or(deadline, |requested| requested.min(deadline));
            self.check(&self.stopped, deadline)?;
            let retention = input.context().into_parts().retention;
            let job = Job::admit(&self.jobs, Some(retention))?;
            let channel = oneshot::channel();
            Ok::<_, NGError>((deadline, job, channel))
        })();
        let (deadline, job, (send, receive)) = match prepared {
            Ok(value) => value,
            Err(error) => return input.map(|_| Err(error)),
        };
        let cancelled = self.stopped.child_token();
        {
            let mut tasks = self.tasks.lock().await;
            if let Err(error) = self.prepare_task_slot(&mut tasks, deadline).await {
                return input.map(|_| Err(error));
            }
            if self.stopping.load(Ordering::Acquire) || input.check().is_err() {
                return input.map(|_| Err(EngineeringError::Stopping.into()));
            }
            let service = match self.owner.upgrade() {
                Some(service) => service,
                None => return input.map(|_| Err(EngineeringError::Stopping.into())),
            };
            let job_cancel = cancelled.clone();
            if tasks
                .try_spawn_on(&self.runtime, move || async move {
                    let result =
                        input
                            .then(|work| async move {
                                service.run(work, job, &job_cancel, deadline).await
                            })
                            .await;
                    drop(send.send(result));
                })
                .is_err()
            {
                return failed
                    .map(|()| Err(EngineeringError::Capacity("engineering task metadata").into()));
            }
        }
        let waiter = CallerWait { cancelled };
        let result = timeout_at(deadline, receive).await;
        drop(waiter);
        match result {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                failed.map(|()| Err(EngineeringError::Task(error.to_string()).into()))
            }
            Err(_) => failed.map(|()| Err(EngineeringError::Deadline.into())),
        }
    }

    /// Execute one accepted job; all blocking tasks are awaited before releasing its slot.
    async fn run(
        &self,
        work: Work,
        mut job: Job,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Reply> {
        self.check(cancelled, deadline)?;
        match work {
            Work::Compilation(compiler) => {
                let bytes = compiler.max_bytes();
                let work = compiler.max_work();
                let overhead =
                    std::mem::size_of::<ng_gateway_sdk::engineering::CompilationOutput>()
                        + 2 * std::mem::size_of::<usize>()
                        + std::mem::size_of::<BackingOwner<EngineeringPermit, ByteLease>>();
                if bytes == 0 || bytes > self.settings.max_model_bytes {
                    self.quota.refuse_model_envelope();
                    return Err(EngineeringError::Capacity(
                        "native source compilation envelope/work",
                    )
                    .into());
                }
                if work == 0 || work > self.settings.max_source_work {
                    return Err(EngineeringError::Capacity(
                        "native source compilation envelope/work",
                    )
                    .into());
                }
                let reservation = self.reserve_model(bytes)?;
                let storage = self
                    .original
                    .reserve(overhead)
                    .ok_or(EngineeringError::Capacity(
                        "native source result control bytes",
                    ))?;
                let cancellation = cancelled.clone();
                // Input graphs and construction bytes belong to the actual CPU task.
                // The actual native packet retains the logical count even after supervisor loss.
                let result = job
                    .blocking(
                        &self.runtime,
                        &self.original,
                        (Some(reservation), Some(storage)),
                        move |reservation| {
                            let cancelled = || cancellation.is_cancelled();
                            let context = ng_gateway_sdk::engineering::CompileContext::new(
                                deadline.into_std(),
                                bytes,
                                work,
                                &cancelled,
                            );
                            context.check()?;
                            let value = compiler.execute(context)?;
                            if value.retained_bytes == 0 || value.retained_bytes > bytes {
                                return Err(
                                    ng_gateway_sdk::error::DriverError::ResourceExhausted {
                                        resource:
                                            "native source compiler returned an unadmitted value"
                                                .into(),
                                    },
                                );
                            }
                            let retained_bytes = value.retained_bytes;
                            let (model, storage) = reservation;
                            let mut model = model.take().ok_or_else(|| {
                                ng_gateway_sdk::error::DriverError::ExecutionError(
                                    "native compilation reservation is absent".into(),
                                )
                            })?;
                            let retained = model.split(retained_bytes).ok_or_else(|| {
                                ng_gateway_sdk::error::DriverError::ExecutionError(
                                    "native source result admission cannot be retained".into(),
                                )
                            })?;
                            let storage = storage.take().ok_or_else(|| {
                                DriverError::ExecutionError(
                                    "native compilation result storage is absent".into(),
                                )
                            })?;
                            Ok(Arc::new(
                                ng_gateway_sdk::engineering::CompilationOutput::new(
                                    value.value,
                                    retained_bytes,
                                    Box::new(BackingOwner::new(retained, storage)),
                                ),
                            ))
                        },
                    )
                    .await?
                    .0;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Compilation(result))
            }
            Work::Document { bytes, principal } => {
                let limits = self.limits();
                let source = job
                    .blocking(&self.runtime, &self.original, (), move |_| {
                        Source::document(Bytes::from(bytes), limits)
                    })
                    .await?
                    .0?;
                self.check(cancelled, deadline)?;
                let decision = timeout_at(deadline, self.authorize_import(&principal))
                    .await
                    .map_err(|_| EngineeringError::Deadline)??;
                let info = self
                    .persist(
                        &mut job,
                        SourceOwner {
                            source,
                            _model: None,
                            _source_admission: None,
                        },
                        cancelled,
                        deadline,
                        SourceCommit {
                            principal: &principal,
                            policy_revision: decision.policy_revision,
                            binding: None,
                        },
                    )
                    .await?;
                drop(job);
                Ok(Reply::Import(info))
            }
            Work::Info { digest } => {
                let info = self.info(digest).await?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Info(info))
            }
            Work::Contract { channel_id } => {
                if channel_id <= 0 {
                    return Err(EngineeringError::InvalidInput(
                        "IED contract channel identity must be positive".into(),
                    )
                    .into());
                }
                let output = self.reserve_page()?;
                let page = self
                    .capture_store
                    .current_contract(channel_id, self.settings.max_browse_bytes)
                    .await?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Contract(Box::new(EngineeringOutput::new(
                    page,
                    Box::new(output),
                ))))
            }
            Work::VerifyPublication {
                channel_id,
                revision,
            } => {
                let mut after = None;
                loop {
                    self.check(cancelled, deadline)?;
                    let digests = self
                        .capture_store
                        .activation_originals_page(channel_id, revision, after)
                        .await?;
                    if digests.is_empty() {
                        if after.is_none() {
                            return Err(EngineeringError::Integrity(
                                "published revision has no durable original",
                            )
                            .into());
                        }
                        break;
                    }
                    for digest in digests {
                        self.check(cancelled, deadline)?;
                        let info = self.info(digest).await?;
                        self.verify_original(&mut job, &info, cancelled, deadline)
                            .await?;
                        after = Some(digest);
                    }
                }
                Ok(Reply::VerifiedPublication)
            }
            Work::Publication {
                digest,
                request,
                coordinator,
            } => {
                match &request.acquisition {
                    ng_gateway_domain::domain::engineering_publication::PublicationAcquisition::Mms {mapping,contract}=>{
                        self.validate_mapping(mapping)?;
                        contract.validate()?;
                    }
                    ng_gateway_domain::domain::engineering_publication::PublicationAcquisition::Goose {mapping}=>{
                        super::goose_mapping::validate(digest,mapping,&self.settings)
                            .inspect_err(|_| self.observe_mapping_item_refusal(mapping.points.len()))?;
                    }
                }
                let snapshot_admission = self
                    .quota
                    .reserve(
                        &self.publication_snapshots,
                        Lane::PublicationSnapshot,
                        self.settings.max_mapping_bytes as u32,
                    )
                    .ok_or(EngineeringError::Capacity(
                        "engineering publication snapshot bytes",
                    ))?;
                let output = self.reserve_mapping_output()?;
                let info = self.info(digest).await?;
                for document in request
                    .acquisition
                    .contract()
                    .into_iter()
                    .flat_map(|contract| &contract.documents)
                {
                    let info = self.info(document.digest).await?;
                    self.verify_original(&mut job, &info, cancelled, deadline)
                        .await?;
                }
                let model = self
                    .load_model(&mut job, &info, cancelled, deadline)
                    .await?;
                let mut goose_inputs = Vec::new();
                if let ng_gateway_domain::domain::engineering_publication::PublicationAcquisition::Goose {mapping}=&request.acquisition {
                    if !matches!(info.source,AssetSource::Scl {..}) {return Err(EngineeringError::InvalidInput("GOOSE publication primary original must be SCL".into()).into());}
                    goose_inputs.try_reserve_exact(mapping.sources.len()).map_err(|_|EngineeringError::Capacity("GOOSE publication source references"))?;
                    for source in &mapping.sources {
                        self.check(cancelled,deadline)?;
                        let observation=self.info(source.selection.observation.digest).await?;
                        GoosePlanner::validate_sources(&info,&observation)?;
                        let graph=self.load_model(&mut job, &observation,cancelled,deadline).await?;
                        let declarations=self.native_declarations(&mut job, &observation,None,cancelled,deadline).await?;
                        goose_inputs.push(super::goose_mapping::SourceInput {observation:graph,declarations});
                    }
                }
                let snapshot = coordinator
                    .publication_snapshot(&request, &self.settings)
                    .await?;
                self.check(cancelled, deadline)?;
                let settings = self.settings.clone();
                let material_coordinator = Arc::clone(&coordinator);
                let compile_cancelled = cancelled.clone();
                let (proposal, (snapshot_admission, _)) = job.blocking(&self.runtime, &self.original, (snapshot_admission, Some(output)), move |retained| {
                        let mapping=match &request.acquisition {
                            ng_gateway_domain::domain::engineering_publication::PublicationAcquisition::Mms {mapping,..}=>
                                ng_gateway_domain::domain::engineering_publication::PublicationMapping::from(Mapper::new(model.model(),settings.max_mapping_points,settings.max_mapping_bytes).compile(digest,mapping)?),
                            ng_gateway_domain::domain::engineering_publication::PublicationAcquisition::Goose {mapping}=>
                                ng_gateway_domain::domain::engineering_publication::PublicationMapping::from(super::goose_mapping::compile(digest,mapping,model.model(),&goose_inputs,&settings,&mut ||{
                                    if compile_cancelled.is_cancelled() {Err(EngineeringError::Stopping)}
                                    else if Instant::now()>=deadline {Err(EngineeringError::Deadline)}else{Ok(())}
                                })?),
                        };
                        let output = retained.1.take().ok_or(EngineeringError::Integrity("publication output reservation is absent"))?;
                        coordinator.prepare_publication(
                            *request,
                            EngineeringOutput::new(mapping, Box::new(output)),
                            snapshot,
                            settings,
                        )
                    })
                    .await?;
                let mut proposal = proposal?;
                self.check(cancelled, deadline)?;
                material_coordinator
                    .check_publication_names(&proposal)
                    .await?;
                self.check(cancelled, deadline)?;
                // The complete publication CPU job has joined. Native material preparation
                // may now call this same Originals owner; retaining this slot would reject
                // its own nested work when max_jobs is one. Snapshot/output reservations
                // and the admitted outer completion task remain owned throughout.
                drop(job);
                material_coordinator
                    .prepare_publication_materials(
                        &mut proposal,
                        deadline.into_std(),
                        cancelled.child_token(),
                    )
                    .await?;
                self.check(cancelled, deadline)?;
                drop(snapshot_admission);
                Ok(Reply::Publication(Box::new(proposal)))
            }
            Work::Capture {
                request,
                principal,
                capabilities,
            } => {
                let reservation = self.reserve_model(self.settings.max_model_bytes)?;
                let declarations_admission = self.reserve_page()?;
                let declarations = self
                    .capture_store
                    .capture_declarations(
                        request.channel_id,
                        request.configuration_revision,
                        self.settings.max_browse_bytes,
                    )
                    .await?;
                self.verify_capture_documents(&mut job, &declarations, cancelled, deadline)
                    .await?;
                let capture = capture::capture(
                    capabilities.as_ref(),
                    CaptureJob {
                        channel_id: request.channel_id,
                        revision: request.configuration_revision,
                        domains: request.domains,
                        principal: principal.clone(),
                        declarations,
                    },
                    self.settings.max_input_bytes,
                    deadline.into_std(),
                    cancelled.child_token(),
                )
                .await?;
                self.check(cancelled, deadline)?;
                self.verify_capture_documents(&mut job, &capture.declarations, cancelled, deadline)
                    .await?;
                let limits = self.limits();
                let metadata = capture.metadata;
                let original = capture.original;
                let (source, reservation) = job
                    .blocking(&self.runtime, &self.original, reservation, move |_| {
                        Source::parse_mms(original, metadata, limits)
                    })
                    .await?;
                let source = source?;
                let (source, model) = self.compile(&mut job, source, reservation).await?;
                let policy_revision = loop {
                    let read = capture.binding.verify().await?;
                    let write =
                        tokio::time::timeout_at(deadline, self.authorize_import(&principal))
                            .await
                            .map_err(|_| EngineeringError::Deadline)??;
                    if read.policy_revision == write.policy_revision {
                        break write.policy_revision;
                    }
                    self.check(cancelled, deadline)?;
                };
                let evidence = SourceCommit {
                    binding: Some(capture.binding.as_ref()),
                    principal: &principal,
                    policy_revision,
                };
                let info = self
                    .persist(&mut job, source, cancelled, deadline, evidence)
                    .await?;
                drop(declarations_admission);
                self.cache_graph(&info, model)?;
                drop(job);
                Ok(Reply::Import(info))
            }
            Work::Import { bytes, principal } => {
                let reservation = self.reserve_model(self.settings.max_model_bytes)?;
                let limits = self.limits();
                let (source, reservation) = job
                    .blocking(&self.runtime, &self.original, reservation, move |_| {
                        Source::parse_scl(Bytes::from(bytes), limits)
                    })
                    .await?;
                let source = source?;
                self.check(cancelled, deadline)?;
                let validator = self.validator.as_ref().ok_or_else(|| self.unavailable())?;
                validator
                    .validate(
                        Dialect::Scl(
                            source
                                .scl_input()
                                .ok_or(EngineeringError::Integrity(
                                    "SCL import has no XML profile",
                                ))?
                                .0,
                        ),
                        source.original.clone(),
                        cancelled,
                        deadline,
                    )
                    .await?;
                let (source, model) = self.compile(&mut job, source, reservation).await?;
                self.check(cancelled, deadline)?;
                let decision = timeout_at(deadline, self.authorize_import(&principal))
                    .await
                    .map_err(|_| EngineeringError::Deadline)??;
                let info = self
                    .persist(
                        &mut job,
                        source,
                        cancelled,
                        deadline,
                        SourceCommit {
                            principal: &principal,
                            policy_revision: decision.policy_revision,
                            binding: None,
                        },
                    )
                    .await?;
                self.cache_graph(&info, model)?;
                drop(job);
                Ok(Reply::Import(info))
            }
            Work::Nsd {
                role,
                bytes,
                principal,
            } => {
                let reservation = self.reserve_model(self.settings.max_model_bytes)?;
                let (source, model) = self
                    .namespace_source(
                        &mut job,
                        (Bytes::from(bytes), reservation),
                        role,
                        self.settings.max_input_bytes,
                        cancelled,
                        deadline,
                    )
                    .await?;
                self.check(cancelled, deadline)?;
                let decision = timeout_at(deadline, self.authorize_import(&principal))
                    .await
                    .map_err(|_| EngineeringError::Deadline)??;
                let info = self
                    .persist(
                        &mut job,
                        source,
                        cancelled,
                        deadline,
                        SourceCommit {
                            principal: &principal,
                            policy_revision: decision.policy_revision,
                            binding: None,
                        },
                    )
                    .await?;
                self.cache_graph(&info, model)?;
                drop(job);
                Ok(Reply::Import(info))
            }
            Work::Preview {
                digest,
                offset,
                limit,
            } => {
                if limit == 0 || limit > self.settings.max_preview_page {
                    self.observe_page_item_refusal(limit);
                    return Err(EngineeringError::InvalidInput(
                        "preview page exceeds its item budget".into(),
                    )
                    .into());
                }
                let output = self.reserve_page()?;
                let info = self.info(digest).await?;
                let model = self
                    .load_model(&mut job, &info, cancelled, deadline)
                    .await?;
                self.check(cancelled, deadline)?;
                let page = Browser::new(
                    model.model(),
                    digest,
                    self.settings.max_preview_page,
                    self.settings.max_browse_bytes,
                )
                .preview(info, offset, limit)?;
                drop(job);
                Ok(Reply::Preview(EngineeringOutput::new(
                    page,
                    Box::new(output),
                )))
            }
            #[cfg(test)]
            Work::InspectModel {
                digest,
                max_bytes,
                max_model_bytes,
            } => {
                let info = self.info(digest).await?;
                if info.size_bytes > max_bytes as u64
                    || self.settings.max_model_bytes > max_model_bytes
                {
                    return Err(EngineeringError::Capacity(
                        "requested source original/model bounds",
                    )
                    .into());
                }
                let graph: Arc<dyn ng_gateway_sdk::engineering::Graph> = if matches!(
                    info.source,
                    ng_gateway_domain::domain::engineering::AssetSource::Nsd { .. }
                ) {
                    self.load_namespace(&mut job, &info, cancelled, deadline)
                        .await?
                } else {
                    self.load_model(&mut job, &info, cancelled, deadline)
                        .await?
                };
                let declarations = self
                    .native_declarations(&mut job, &info, None, cancelled, deadline)
                    .await?;
                let provenance = source_provenance(info.source)?;
                drop(job);
                Ok(Reply::InspectedModel(InspectedModel {
                    digest,
                    provenance,
                    graph,
                    declarations,
                }))
            }
            Work::Original { digest, max_bytes } => {
                let info = self.info(digest).await?;
                let (source, bytes) = self.read_original_bytes(&mut job, info, max_bytes).await?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Original(EngineeringOriginal { source, bytes }))
            }
            Work::ModelInput {
                digest,
                max_bytes,
                max_model_bytes,
            } => {
                let source = self
                    .verified_model_input(
                        &mut job,
                        digest,
                        max_bytes,
                        max_model_bytes,
                        cancelled,
                        deadline,
                    )
                    .await?;
                drop(job);
                Ok(Reply::ModelInput(source))
            }
            Work::Mapping { digest, request } => {
                self.validate_mapping(&request)?;
                let output = self.reserve_mapping_output()?;
                let info = self.info(digest).await?;
                let model = self
                    .load_model(&mut job, &info, cancelled, deadline)
                    .await?;
                self.check(cancelled, deadline)?;
                let maximum_points = self.settings.max_mapping_points;
                let maximum_bytes = self.settings.max_mapping_bytes;
                let page = job
                    .blocking(&self.runtime, &self.original, Some(output), move |output| {
                        let page = Mapper::new(model.model(), maximum_points, maximum_bytes)
                            .compile(digest, &request)?;
                        let output = output.take().ok_or(EngineeringError::Integrity(
                            "mapping output reservation is absent",
                        ))?;
                        Ok::<_, EngineeringError>(EngineeringOutput::new(page, Box::new(output)))
                    })
                    .await?
                    .0?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Mapping(page))
            }
            Work::GooseSource(request) => {
                GoosePlanner::validate(&request)?;
                let bytes = u32::try_from(self.settings.max_source_bytes)
                    .map_err(|_| EngineeringError::Capacity("GOOSE source byte budget overflow"))?;
                let output = PageReservation::new(
                    &self.source_outputs,
                    bytes as usize,
                    "retained GOOSE source-plan bytes",
                )?;
                let scratch = Arc::clone(&self.source_scratch)
                    .try_acquire_many_owned(bytes)
                    .map_err(|_| EngineeringError::Capacity("GOOSE source construction bytes"))?;
                let declaration_info = self.info(request.declaration.digest).await?;
                let observation_info = self.info(request.observation.digest).await?;
                GoosePlanner::validate_sources(&declaration_info, &observation_info)?;
                let declaration = self
                    .load_model(&mut job, &declaration_info, cancelled, deadline)
                    .await?;
                let observation = self
                    .load_model(&mut job, &observation_info, cancelled, deadline)
                    .await?;
                let capture_assets =
                    Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
                let capture_info = observation_info.clone();
                if capture_info
                    .size_bytes
                    .checked_mul(4)
                    .is_none_or(|required| required > u64::from(bytes))
                {
                    return Err(
                        EngineeringError::Capacity("GOOSE captured declaration scratch").into(),
                    );
                }
                let (captured_declarations, scratch) = job
                    .blocking(&self.runtime, &self.original, scratch, move |_| {
                        let original = capture_assets.read(&capture_info)?;
                        super::observed::captured_declarations(
                            &original,
                            &capture_info.source,
                            (bytes as usize).checked_sub(original.len()).ok_or(
                                EngineeringError::Capacity("GOOSE captured original bytes"),
                            )?,
                        )
                    })
                    .await?;
                let captured_declarations = captured_declarations?;
                self.verify_capture_documents(
                    &mut job,
                    &captured_declarations,
                    cancelled,
                    deadline,
                )
                .await?;
                if let ng_gateway_domain::domain::ied_contract::CapturedDeclarations::Published {
                    snapshot,
                } = &captured_declarations
                {
                    for claim in &snapshot.contract.substitution {
                        let original = self.info(claim.source).await?;
                        if !matches!(
                            original.source,
                            ng_gateway_domain::domain::engineering::AssetSource::Document {}
                        ) {
                            return Err(EngineeringError::Integrity(
                                "PICS assertion source is not a supporting original",
                            )
                            .into());
                        }
                        self.verify_original(&mut job, &original, cancelled, deadline)
                            .await?;
                    }
                }
                let mut namespace_owners = Vec::new();
                let originals = request
                    .namespaces
                    .data
                    .iter()
                    .copied()
                    .map(|digest| (digest, ng_gateway_sdk::engineering::NsdRole::Data))
                    .chain(request.namespaces.services.iter().flat_map(|binding| {
                        [
                            (
                                binding.service,
                                ng_gateway_sdk::engineering::NsdRole::Service,
                            ),
                            (
                                binding.applicability,
                                ng_gateway_sdk::engineering::NsdRole::Applicability,
                            ),
                        ]
                    }));
                for (digest, role) in originals {
                    if namespace_owners.iter().any(
                        |(info, _): &(
                            AssetInfo,
                            Arc<
                                ng_gateway_sdk::engineering::Compiled<
                                    ng_proto_iec61850::nsd::Document,
                                >,
                            >,
                        )| info.digest == digest,
                    ) {
                        continue;
                    }
                    self.check(cancelled, deadline)?;
                    let info = self.info(digest).await?;
                    if !matches!(&info.source, ng_gateway_domain::domain::engineering::AssetSource::Nsd { identity, .. } if identity.role() == role)
                    {
                        return Err(EngineeringError::Integrity(
                            "GOOSE namespace original has a different committed role",
                        )
                        .into());
                    }
                    let owner = self
                        .load_namespace(&mut job, &info, cancelled, deadline)
                        .await?;
                    namespace_owners.try_reserve(1).map_err(|_| {
                        EngineeringError::Capacity("retained namespace source references")
                    })?;
                    namespace_owners.push((info, owner));
                }
                self.check(cancelled, deadline)?;
                let settings = self.settings.clone();
                let source_cancelled = cancelled.clone();
                let page = job
                    .blocking(
                        &self.runtime,
                        &self.original,
                        (scratch, Some(output)),
                        move |retained| {
                            let mut namespaces = Vec::new();
                            namespaces
                                .try_reserve_exact(namespace_owners.len())
                                .map_err(|_| {
                                    EngineeringError::Capacity(
                                        "namespace borrowed source references",
                                    )
                                })?;
                            for (info, owner) in &namespace_owners {
                                namespaces.push(NamespaceOriginal {
                                    model: owner.model(),
                                    info,
                                });
                            }
                            let result = GoosePlanner::new(&settings).compile(
                            GooseInput {
                                captured_declarations,
                                namespaces,
                                declaration: declaration.model(),
                                declaration_info,
                                observation: observation.model(),
                                observation_info,
                            },
                            request,
                            &mut || {
                                if source_cancelled.is_cancelled() {
                                    Err(ng_proto_iec61850::error::ProtocolError::Cancelled)
                                } else if Instant::now() >= deadline {
                                    Err(ng_proto_iec61850::error::ProtocolError::DeadlineExceeded)
                                } else {
                                    Ok(())
                                }
                            },
                        );
                            let page = result?;
                            let output = retained.1.take().ok_or(EngineeringError::Integrity(
                                "GOOSE output reservation is absent",
                            ))?;
                            Ok::<_, EngineeringError>(EngineeringOutput::new(
                                page,
                                Box::new(output),
                            ))
                        },
                    )
                    .await?
                    .0?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::GooseSource(Box::new(page)))
            }
            Work::Comparison(request) => {
                Comparer::validate(&request, self.settings.max_preview_page)
                    .inspect_err(|_| self.observe_page_item_refusal(request.limit))?;
                let output = self.reserve_page()?;
                let declaration_info = self.info(request.declaration.digest).await?;
                let observation_info = self.info(request.observation.digest).await?;
                Comparer::validate_sources(&declaration_info, &observation_info)?;
                let declaration = self
                    .load_model(&mut job, &declaration_info, cancelled, deadline)
                    .await?;
                let observation = self
                    .load_model(&mut job, &observation_info, cancelled, deadline)
                    .await?;
                let declarations = self
                    .native_declarations(&mut job, &observation_info, None, cancelled, deadline)
                    .await?;
                self.check(cancelled, deadline)?;
                let settings = self.settings.clone();
                // The retained host job owns both model reservations, its configured
                // comparison scratch bound and this bounded CPU worker until join.
                let comparison_cancelled = cancelled.clone();
                let quota = Arc::clone(&self.quota);
                let page = job.blocking(&self.runtime, &self.original, Some(output), move |output| {
                        let page = Comparer::new(&settings, &quota).page(
                            ComparisonSources {
                                declaration: declaration.model(),
                                declaration_info,
                                observation: observation.model(),
                                observation_info,
                                declarations: &declarations,
                            },
                            request,
                            &mut || {
                                if comparison_cancelled.is_cancelled() {
                                    Err(ng_proto_iec61850::engineering::comparison::Error::Cancelled)
                                } else if Instant::now() >= deadline {
                                    Err(ng_proto_iec61850::engineering::comparison::Error::Deadline)
                                } else { Ok(()) }
                            },
                        )?;
                        let output = output.take().ok_or(EngineeringError::Integrity("comparison output reservation is absent"))?;
                        Ok::<_, EngineeringError>(EngineeringOutput::new(page, Box::new(output)))
                    })
                    .await?.0?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Comparison(Box::new(page)))
            }
            Work::Browse { digest, request } => {
                Browser::validate_request(&request, self.settings.max_preview_page)
                    .inspect_err(|_| self.observe_page_item_refusal(request.limit))?;
                let output = self.reserve_page()?;
                let info = self.info(digest).await?;
                let model = self
                    .load_model(&mut job, &info, cancelled, deadline)
                    .await?;
                self.check(cancelled, deadline)?;
                let page = Browser::new(
                    model.model(),
                    digest,
                    self.settings.max_preview_page,
                    self.settings.max_browse_bytes,
                )
                .page(request)?;
                drop(job);
                Ok(Reply::Browse(EngineeringOutput::new(
                    page,
                    Box::new(output),
                )))
            }
        }
    }

    async fn read_original_bytes(
        &self,
        job: &mut Job,
        info: AssetInfo,
        max_bytes: usize,
    ) -> NGResult<(AssetSource, Bytes)> {
        if info.size_bytes > max_bytes as u64 {
            return Err(EngineeringError::Capacity("requested original source bytes").into());
        }
        let output = Arc::clone(&self.outputs)
            .try_acquire_many_owned(
                u32::try_from(info.size_bytes)
                    .ok()
                    .ok_or(EngineeringError::Integrity("download length overflow"))?,
            )
            .map_err(|_| EngineeringError::Capacity("retained original download bytes"))?;
        let store = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let source = info.source.clone();
        let bytes = job
            .blocking(&self.runtime, &self.original, Some(output), move |output| {
                let bytes = store.read(&info)?;
                let output = output.take().ok_or(EngineeringError::Integrity(
                    "original output reservation is absent",
                ))?;
                Ok::<_, EngineeringError>(Bytes::from_owner(BackingOwner::new(
                    bytes.into_boxed_slice(),
                    output,
                )))
            })
            .await?
            .0?;
        Ok((source, bytes))
    }

    async fn verified_model_input(
        &self,
        job: &mut Job,
        digest: AssetDigest,
        max_bytes: usize,
        max_model_bytes: usize,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<ModelInput> {
        let info = self.info(digest).await?;
        if self.settings.max_model_bytes > max_model_bytes || info.size_bytes > max_bytes as u64 {
            return Err(
                EngineeringError::Capacity("requested source original/model bounds").into(),
            );
        }
        if matches!(info.source, AssetSource::Mms { .. }) {
            return self
                .verified_mms_input(job, info, max_bytes, cancelled, deadline)
                .await;
        }
        if !matches!(
            info.source,
            AssetSource::Scl { .. } | AssetSource::Nsd { .. }
        ) {
            return Err(EngineeringError::InvalidInput(
                "source does not have a model parser".into(),
            )
            .into());
        }
        let (metadata, original) = self.read_original_bytes(job, info, max_bytes).await?;
        if let AssetSource::Nsd { schema, .. } = &metadata {
            let format = nsd::schema::Format::ALL
                .into_iter()
                .find(|format| format.identifier() == schema.as_str())
                .ok_or(EngineeringError::Integrity(
                    "committed NSD schema is unknown",
                ))?;
            self.check(cancelled, deadline)?;
            self.validator
                .as_ref()
                .ok_or_else(|| self.unavailable())?
                .validate(Dialect::Nsd(format), original.clone(), cancelled, deadline)
                .await?;
            self.check(cancelled, deadline)?;
            let limits = nsd::Limits {
                max_input_bytes: original.len(),
                max_work: self.settings.max_source_work,
                max_bytes: self.settings.max_model_bytes,
                ..nsd::Limits::default()
            };
            return Ok(ModelInput {
                source: Original::new(digest, source_provenance(metadata)?, original),
                declarations: DeclarationSource::NotApplicable,
                bounds: ModelBounds::Nsd(NgNsdParseLimits {
                    max_input_bytes: limits.max_input_bytes as u64,
                    max_work: limits.max_work as u64,
                    max_nodes: limits.max_nodes as u64,
                    max_depth: limits.max_depth as u64,
                    max_bytes: limits.max_bytes as u64,
                }),
            });
        }
        let normalization_limit = EngineeringAssetQuotaLimits::MAX_INPUT_BYTES;
        let mut limits = self.limits();
        let parse_limits = Limits {
            max_input_bytes: normalization_limit,
            ..limits
        };
        let scratch = self.reserve_model(self.settings.max_model_bytes)?;
        let parsing = original.clone();
        let (source, scratch) = job
            .blocking(&self.runtime, &self.original, scratch, move |_| {
                Source::reload(parsing, &metadata, parse_limits)
            })
            .await?;
        let source = source?;
        self.check(cancelled, deadline)?;
        let (profile, parser_input) = source.scl_input().ok_or(EngineeringError::Integrity(
            "SCL original lost its parsed profile",
        ))?;
        limits.max_input_bytes = parser_input.len();
        self.validator
            .as_ref()
            .ok_or_else(|| self.unavailable())?
            .validate(Dialect::Scl(profile), original.clone(), cancelled, deadline)
            .await?;
        let provenance = source_provenance(source.metadata())?;
        drop(source);
        drop(scratch);
        self.check(cancelled, deadline)?;
        let limits = NgSclParseLimits {
            max_input_bytes: limits.max_input_bytes as u64,
            max_events: limits.max_events as u64,
            max_xml_nodes: limits.max_xml_nodes as u64,
            max_xml_depth: limits.max_xml_depth as u64,
            max_token_bytes: limits.max_token_bytes as u64,
            max_attributes_per_node: limits.max_attributes_per_node as u64,
            max_decoded_bytes: limits.max_decoded_bytes as u64,
            max_namespace_work: limits.max_namespace_work as u64,
            max_reference_work: limits.max_reference_work as u64,
            max_model_nodes: limits.max_model_nodes as u64,
            max_model_bytes: limits.max_model_bytes as u64,
            max_type_depth: limits.max_type_depth as u64,
            max_expanded_elements: limits.max_expanded_elements as u64,
        };
        Ok(ModelInput {
            source: Original::new(digest, provenance, original),
            declarations: DeclarationSource::NotApplicable,
            bounds: ModelBounds::Scl {
                normalization_limit,
                limits,
            },
        })
    }

    /// Establish capture authority and documentary provenance before exposing original MMS bytes.
    async fn verified_mms_input(
        &self,
        job: &mut Job,
        info: AssetInfo,
        max_bytes: usize,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<ModelInput> {
        let digest = info.digest;
        let (metadata, original) = self
            .read_original_bytes(job, info.clone(), max_bytes)
            .await?;
        self.check(cancelled, deadline)?;
        let provenance = source_provenance(metadata.clone())?;
        let maximum = self.settings.max_model_bytes;
        mms_replay::archive_scratch(maximum, original.len())
            .map_err(super::observed::replay_error)?;
        let declarations = match &metadata {
            AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Published { .. },
                ..
            } => {
                self.native_declarations(job, &info, Some(original.clone()), cancelled, deadline)
                    .await?
            }
            AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Unrecorded {},
                ..
            } => {
                let scratch = self.reserve_model(maximum)?;
                let parsing = original.clone();
                let (claims, scratch) = job
                    .blocking(&self.runtime, &self.original, scratch, move |_| {
                        super::observed::captured_declarations(&parsing, &metadata, maximum)
                    })
                    .await?;
                if !matches!(claims?, CapturedDeclarations::Unrecorded {}) {
                    return Err(
                        EngineeringError::Integrity("unexpected captured declarations").into(),
                    );
                }
                drop(scratch);
                DeclarationSource::Unrecorded
            }
            _ => return Err(EngineeringError::Integrity("MMS original role changed").into()),
        };
        self.check(cancelled, deadline)?;
        Ok(ModelInput {
            source: Original::new(digest, provenance, original),
            bounds: ModelBounds::Mms { max_bytes: maximum },
            declarations,
        })
    }

    /// Native preparation reads only the exact historical snapshot in the verified MMS original.
    /// Original+archive scratch and retained contract have independent shared host admissions.
    async fn native_declarations(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        original: Option<Bytes>,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<ng_gateway_sdk::engineering::DeclarationSource> {
        self.check(cancelled, deadline)?;
        let snapshot_digest = match &info.source {
            ng_gateway_domain::domain::engineering::AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Published { snapshot_digest },
                ..
            } => *snapshot_digest,
            ng_gateway_domain::domain::engineering::AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Unrecorded {},
                ..
            } => return Ok(DeclarationSource::Unrecorded),
            _ => return Ok(DeclarationSource::NotApplicable),
        };
        let maximum = self.settings.max_source_bytes;
        if info
            .size_bytes
            .checked_mul(4)
            .is_none_or(|value| value > maximum as u64)
        {
            return Err(EngineeringError::Capacity(
                "native captured declarations original/archive scratch",
            )
            .into());
        }
        let scratch =
            Arc::clone(&self.source_scratch)
                .try_acquire_many_owned(u32::try_from(maximum).map_err(|_| {
                    EngineeringError::Capacity("native declaration scratch overflow")
                })?)
                .map_err(|_| EngineeringError::Capacity("native declaration scratch admission"))?;
        let retention = Arc::clone(&self.source_outputs)
            .try_acquire_many_owned(
                u32::try_from(MAX_CONTRACT_BYTES.checked_mul(2).ok_or(
                    EngineeringError::Capacity("native declaration retention overflow"),
                )?)
                .map_err(|_| EngineeringError::Capacity("native declaration retention overflow"))?,
            )
            .map_err(|_| EngineeringError::Capacity("retained native declaration output"))?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let metadata = info.clone();
        let parse_cancelled = cancelled.clone();
        let (claims, (scratch, mut retention)) = job
            .blocking(
                &self.runtime,
                &self.original,
                (scratch, retention),
                move |_| {
                    if parse_cancelled.is_cancelled() {
                        return Err(EngineeringError::Stopping.into());
                    }
                    if Instant::now() >= deadline {
                        return Err(EngineeringError::Deadline.into());
                    }
                    let original = match original {
                        Some(original) => original,
                        None => Bytes::from(assets.read(&metadata)?),
                    };
                    let value =
                        super::observed::captured_declarations(
                            &original,
                            &metadata.source,
                            maximum.checked_sub(original.len()).ok_or(
                                EngineeringError::Capacity("native captured original scratch"),
                            )?,
                        )?;
                    if parse_cancelled.is_cancelled() {
                        return Err(EngineeringError::Stopping.into());
                    }
                    if Instant::now() >= deadline {
                        return Err(EngineeringError::Deadline.into());
                    }
                    Ok::<_, NGError>(value)
                },
            )
            .await?;
        let claims = claims?;
        self.check(cancelled, deadline)?;
        self.verify_capture_documents(job, &claims, cancelled, deadline)
            .await?;
        let CapturedDeclarations::Published { snapshot } = claims else {
            return Err(EngineeringError::Integrity(
                "native declaration snapshot contradicts capture provenance",
            )
            .into());
        };
        let contract = snapshot.contract;
        let reserved = contract
            .retained_bytes()?
            .checked_add(
                std::mem::size_of::<Compiled<IedContract>>()
                    + std::mem::size_of::<EngineeringPermit>()
                    + 2 * std::mem::size_of::<usize>(),
            )
            .ok_or(EngineeringError::Capacity(
                "native declaration complete owner bytes",
            ))?;
        let excess =
            retention
                .num_permits()
                .checked_sub(reserved)
                .ok_or(EngineeringError::Capacity(
                    "retained native declaration envelope",
                ))?;
        let released = retention.split(excess).ok_or(EngineeringError::Integrity(
            "native declaration reservation split",
        ))?;
        drop(released);
        drop(scratch);
        self.check(cancelled, deadline)?;
        Ok(DeclarationSource::Published {
            snapshot_digest,
            contract: Arc::new(Compiled::new(contract, reserved, Box::new(retention))),
        })
    }

    /// Record only refusals that reach the original installed page-item ceiling.
    fn observe_page_item_refusal(&self, requested: usize) {
        if requested > self.settings.max_preview_page {
            self.quota.refuse_page_items();
        }
    }

    /// Admission stays attached to every returned page until its last encoded body owner.
    fn reserve_page(&self) -> Result<PageReservation, EngineeringError> {
        PageReservation::observed(
            &self.quota,
            &self.page_outputs,
            Lane::Page,
            self.settings.max_browse_bytes,
            "retained engineering page bytes",
        )
    }

    /// An output remains charged through both standalone mapping and publication consumers.
    fn reserve_mapping_output(&self) -> Result<PageReservation, EngineeringError> {
        PageReservation::observed(
            &self.quota,
            &self.mapping_outputs,
            Lane::MappingOutput,
            self.settings.max_mapping_bytes,
            "retained engineering mapping bytes",
        )
    }

    /// Preserve the original validator's exact error and record its installed count refusal.
    fn validate_mapping(&self, request: &MappingRequest) -> Result<(), EngineeringError> {
        Mapper::validate(request, self.settings.max_mapping_points).inspect_err(|_| {
            self.observe_mapping_item_refusal(request.points.len().max(request.reports.len()));
        })
    }

    /// Count only requests that exceed the installed mapping item limit.
    fn observe_mapping_item_refusal(&self, requested: usize) {
        if requested > self.settings.max_mapping_points {
            self.quota.refuse_mapping_items();
        }
    }

    /// Derive explicit pure-kernel limits from startup settings.
    fn limits(&self) -> Limits {
        Limits {
            max_input_bytes: self.settings.max_input_bytes,
            max_model_bytes: self.settings.max_model_bytes,
            ..Limits::default()
        }
    }

    /// Reject expiry/stop at every publication boundary without aborting owned cleanup.
    fn check(
        &self,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> Result<(), EngineeringError> {
        if self.stopping.load(Ordering::Acquire) || cancelled.is_cancelled() {
            Err(EngineeringError::Stopping)
        } else if Instant::now() >= deadline {
            Err(EngineeringError::Deadline)
        } else {
            Ok(())
        }
    }

    /// Map the retained startup error into actual API unavailability.
    fn unavailable(&self) -> EngineeringError {
        EngineeringError::ValidatorUnavailable(
            self.unavailable_reason
                .clone()
                .unwrap_or_else(|| "engineering validator is not initialized".into()),
        )
    }

    /// Read a validated optional record without inventing one from orphan files.
    async fn info(&self, digest: AssetDigest) -> NGResult<AssetInfo> {
        self.asset_reader
            .get(digest)
            .await?
            .ok_or_else(|| EngineeringError::NotFound.into())
    }

    /// Reserve the exact model or native construction envelope after evicting cache references.
    /// References held by active readers and CPU jobs keep their original admission charged.
    fn reserve_model(&self, bytes: usize) -> Result<EngineeringPermit, EngineeringError> {
        let permits = u32::try_from(bytes)
            .ok()
            .filter(|_| bytes > 0 && bytes <= self.settings.max_model_bytes)
            .ok_or_else(|| {
                self.quota.refuse_model_envelope();
                EngineeringError::Capacity("engineering model reservation envelope")
            })?;
        loop {
            if let Some(permit) = self.quota.reserve(&self.models, Lane::Model, permits) {
                return Ok(permit);
            }
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
            if !cache.evict_oldest() {
                self.quota.refuse_model_pool();
                return Err(EngineeringError::Capacity(
                    "retained engineering model bytes",
                ));
            }
        }
    }

    /// Compile only in a count/memory-admitted blocking lane and retain its join.
    async fn compile(
        &self,
        job: &mut Job,
        source: Source,
        permit: EngineeringPermit,
    ) -> NGResult<(
        SourceOwner,
        Arc<ng_gateway_sdk::engineering::Compiled<Model>>,
    )> {
        let mut limits = self.limits();
        if let Some((_, admitted)) = source.scl_input() {
            limits.max_input_bytes = admitted.len();
        }
        job.blocking(&self.runtime, &self.original, Some(permit), move |permit| {
            let model = source.compile(limits)?;
            let permit = permit
                .take()
                .ok_or(EngineeringError::Integrity("model reservation is absent"))?;
            let model = Arc::new(ng_gateway_sdk::engineering::Compiled::new(
                model,
                permit.num_permits(),
                Box::new(permit),
            ));
            let source = SourceOwner {
                source,
                _model: Some(Arc::clone(&model) as Arc<dyn ng_gateway_sdk::engineering::Graph>),
                _source_admission: None,
            };
            Ok((source, model))
        })
        .await?
        .0
    }

    /// The admitted engineering worker retains this streaming CPU/IO task through actual completion.
    /// Each chunk checks the original deadline/retirement outside cache or database locks.
    async fn verify_original(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<()> {
        self.check(cancelled, deadline)?;
        let owner = self.owner.upgrade().ok_or(EngineeringError::Stopping)?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let checked = info.clone();
        let cancel = cancelled.clone();
        job.blocking(&self.runtime, &self.original, (), move |_| {
            assets.verify(&checked, &mut || owner.check(&cancel, deadline))
        })
        .await?
        .0?;
        self.check(cancelled, deadline)?;
        Ok(())
    }

    /// Verify bounded immutable referenced bytes before/after network capture, outside SQL locks.
    async fn verify_capture_documents(
        &self,
        job: &mut Job,
        declarations: &CapturedDeclarations,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<()> {
        let CapturedDeclarations::Published { snapshot } = declarations else {
            return Ok(());
        };
        let mut digests = BTreeSet::from([snapshot.publication.source_digest]);
        digests.extend(
            snapshot
                .contract
                .documents
                .iter()
                .map(|document| document.digest),
        );
        for digest in digests {
            self.check(cancelled, deadline)?;
            let info = self.info(digest).await?;
            self.verify_original(job, &info, cancelled, deadline)
                .await?;
        }
        Ok(())
    }

    async fn persist(
        &self,
        job: &mut Job,
        input: SourceOwner,
        cancelled: &CancellationToken,
        deadline: Instant,
        evidence: SourceCommit<'_>,
    ) -> NGResult<AssetInfo> {
        let publication = Arc::clone(&self.publication).lock_owned().await;
        let source = input.as_ref();
        let metadata = source.metadata();
        self.check(cancelled, deadline)?;
        let runtime = AssetCommitRuntime {
            service: self,
            binding: evidence.binding,
            cancelled,
            deadline,
        };
        runtime.check_binding()?;
        let write = CaptureWrite {
            principal: evidence.principal,
            policy_revision: evidence.policy_revision,
            declaration_max_bytes: evidence.binding.map(|_| self.settings.max_browse_bytes),
        };
        if let Some(info) = self.asset_reader.get(source.digest).await? {
            if info.size_bytes != source.original.len() as u64 || info.source != metadata {
                return Err(EngineeringError::Integrity(
                    "catalog metadata differs from validated original source",
                )
                .into());
            }
            drop(input);
            self.verify_original(job, &info, cancelled, deadline)
                .await?;
            self.capture_store
                .verify_existing(&metadata, &write, &runtime)
                .await?;
            if !self.quota.asset_observation_available() {
                if let Err(error) = self.refresh_asset_usage().await {
                    debug!(%error, "engineering asset quota observation remains unavailable");
                }
            }
            return Ok(info);
        }
        let (count, bytes) = self.refresh_asset_usage().await?;
        if count >= self.settings.max_assets as u64 {
            self.quota.refuse_asset_count();
            return Err(
                EngineeringError::Capacity("durable engineering source count/bytes").into(),
            );
        }
        let Some(after_bytes) = bytes
            .checked_add(source.original.len() as u64)
            .filter(|total| *total <= self.settings.max_asset_bytes)
        else {
            self.quota.refuse_asset_bytes();
            return Err(
                EngineeringError::Capacity("durable engineering source count/bytes").into(),
            );
        };
        let info = AssetInfo {
            digest: source.digest,
            size_bytes: source.original.len() as u64,
            source: metadata,
            imported_by: format!("user:{}", evidence.principal.user_id),
            created_at: Utc::now(),
        };
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let (published, publication) = job
            .blocking(&self.runtime, &self.original, publication, move |_| {
                assets.publish(input.as_ref())
            })
            .await?;
        published?;
        match self
            .capture_store
            .record_new(&info, &write, &runtime)
            .await?
        {
            AssetCommit::Committed(info) => {
                self.quota.observe_assets(count + 1, after_bytes);
                drop(publication);
                Ok(info)
            }
            AssetCommit::Uncertain(error) => {
                self.quota.invalidate_asset_observation();
                Err(error)
            }
            AssetCommit::RolledBack(error) => {
                let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
                let digest = info.digest;
                let (cleaned, publication) = job
                    .blocking(&self.runtime, &self.original, publication, move |_| {
                        assets.remove_orphan(digest)
                    })
                    .await?;
                cleaned?;
                drop(publication);
                Err(error)
            }
        }
    }

    /// Observe durable use under the same publication owner that admits new catalog rows.
    async fn refresh_asset_usage(&self) -> Result<(u64, u64), EngineeringError> {
        let (count, bytes) = self
            .asset_reader
            .usage()
            .await
            .inspect_err(|_| self.quota.invalidate_asset_observation())?;
        self.quota.observe_assets(count, bytes);
        Ok((count, bytes))
    }

    /// Cache complete validated graphs; count eviction does not release active readers.
    fn cache_graph<T: Send + Sync + 'static>(
        &self,
        info: &AssetInfo,
        model: Arc<ng_gateway_sdk::engineering::Compiled<T>>,
    ) -> Result<(), EngineeringError> {
        info.source.validate()?;
        if model.reserved_bytes == 0 || model.reserved_bytes > self.settings.max_model_bytes {
            return Err(EngineeringError::Integrity(
                "cached model does not retain its complete allocation admission",
            ));
        }
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
        cache.tick = cache.tick.saturating_add(1);
        let tick = cache.tick;
        cache.entries.insert(
            info.digest,
            CacheEntry {
                source: info.source.clone(),
                graph: model,
                tick,
            },
        );
        let excess = cache
            .entries
            .len()
            .saturating_sub(self.settings.max_cached_models);
        for _ in 0..excess {
            cache.evict_oldest();
        }
        cache.peak_entries = cache.peak_entries.max(cache.entries.len());
        Ok(())
    }

    /// Reload only digest-verified bytes; online connections never participate in this path.
    async fn load_model(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Arc<ng_gateway_sdk::engineering::Compiled<Model>>> {
        self.check(cancelled, deadline)?;
        info.source.validate()?;
        if matches!(
            info.source,
            ng_gateway_domain::domain::engineering::AssetSource::Document {}
                | ng_gateway_domain::domain::engineering::AssetSource::Nsd { .. }
        ) {
            return Err(EngineeringError::InvalidInput(
                "source is not a server engineering model".into(),
            )
            .into());
        }
        let cached = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
            cache.tick = cache.tick.saturating_add(1);
            let tick = cache.tick;
            cache
                .entries
                .get_mut(&info.digest)
                .map(|entry| {
                    if entry.source != info.source {
                        return Err(EngineeringError::Integrity(
                            "cached source provenance differs from catalog",
                        ));
                    }
                    entry.tick = tick;
                    Ok(Arc::clone(&entry.graph))
                })
                .transpose()?
        };
        if let Some(graph) = cached {
            self.verify_original(job, info, cancelled, deadline).await?;
            return graph
                .downcast_arc::<ng_gateway_sdk::engineering::Compiled<Model>>()
                .map_err(|_| {
                    EngineeringError::Integrity("cached source is not a server model").into()
                });
        }
        let permit = self.reserve_model(self.settings.max_model_bytes)?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let info_copy = info.clone();
        let limits = Limits {
            max_input_bytes: EngineeringAssetQuotaLimits::MAX_INPUT_BYTES,
            ..self.limits()
        };
        let (source, permit) = job
            .blocking(&self.runtime, &self.original, permit, move |_| {
                Source::reload(
                    Bytes::from(assets.read(&info_copy)?),
                    &info_copy.source,
                    limits,
                )
            })
            .await?;
        let source = source?;
        self.check(cancelled, deadline)?;
        if let Some((profile, _)) = source.scl_input() {
            self.validator
                .as_ref()
                .ok_or_else(|| self.unavailable())?
                .validate(
                    Dialect::Scl(profile),
                    source.original.clone(),
                    cancelled,
                    deadline,
                )
                .await?;
        }
        let (_, model) = self.compile(job, source, permit).await?;
        self.check(cancelled, deadline)?;
        self.cache_graph(info, Arc::clone(&model))?;
        Ok(model)
    }

    /// One retained host path validates NSD schema and complete semantics under shared admission.
    async fn namespace_source(
        &self,
        job: &mut Job,
        input: (Bytes, EngineeringPermit),
        role: ng_gateway_sdk::engineering::NsdRole,
        input_limit: usize,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<(
        SourceOwner,
        Arc<ng_gateway_sdk::engineering::Compiled<ng_proto_iec61850::nsd::Document>>,
    )> {
        self.check(cancelled, deadline)?;
        let (original, reservation) = input;
        let limits = ng_proto_iec61850::nsd::Limits {
            max_input_bytes: input_limit,
            max_bytes: self.settings.max_model_bytes,
            max_work: self.settings.max_source_work,
            ..ng_proto_iec61850::nsd::Limits::default()
        };
        let parse_cancelled = cancelled.clone();
        let (result, mut reservation) = job
            .blocking(&self.runtime, &self.original, reservation, move |_| {
                Source::parse_nsd(original, role, limits, &mut || {
                    if parse_cancelled.is_cancelled() || Instant::now() >= deadline {
                        Err(ng_proto_iec61850::nsd::Error::Cancelled)
                    } else {
                        Ok(())
                    }
                })
            })
            .await?;
        let (source, namespace) = result.map_err(|error| {
            if matches!(
                error,
                ng_proto_iec61850::nsd::Error::Capacity {
                    resource: "semantic work",
                    ..
                }
            ) {
                self.quota.refuse_nsd_source_work();
            }
            EngineeringError::InvalidInput(diagnostic(&error.to_string(), 4096))
        })?;
        self.check(cancelled, deadline)?;
        self.validator
            .as_ref()
            .ok_or_else(|| self.unavailable())?
            .validate(
                Dialect::Nsd(namespace.format()),
                source.original.clone(),
                cancelled,
                deadline,
            )
            .await?;
        self.check(cancelled, deadline)?;
        let reserved_bytes = namespace
            .retained_bytes()
            .checked_add(
                std::mem::size_of::<
                    ng_gateway_sdk::engineering::Compiled<ng_proto_iec61850::nsd::Document>,
                >() + 2 * std::mem::size_of::<usize>()
                    + std::mem::size_of::<EngineeringPermit>(),
            )
            .ok_or(EngineeringError::Capacity("complete NSD graph owner"))?;
        if reserved_bytes > reservation.num_permits() {
            return Err(EngineeringError::Capacity("complete retained NSD graph").into());
        }
        let excess = reservation.num_permits() - reserved_bytes;
        let source_admission = reservation
            .split(excess)
            .ok_or(EngineeringError::Integrity(
                "NSD graph admission cannot be trimmed",
            ))?;
        let model = Arc::new(ng_gateway_sdk::engineering::Compiled::new(
            namespace,
            reserved_bytes,
            Box::new(reservation),
        ));
        Ok((
            SourceOwner {
                source,
                _model: Some(Arc::clone(&model) as Arc<dyn ng_gateway_sdk::engineering::Graph>),
                _source_admission: Some(source_admission),
            },
            model,
        ))
    }

    /// Restart/native reads reverify originals and source metadata before exposing a typed graph.
    async fn load_namespace(
        &self,
        job: &mut Job,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Arc<ng_gateway_sdk::engineering::Compiled<ng_proto_iec61850::nsd::Document>>>
    {
        self.check(cancelled, deadline)?;
        if !matches!(
            info.source,
            ng_gateway_domain::domain::engineering::AssetSource::Nsd { .. }
        ) {
            return Err(EngineeringError::Integrity("namespace source role is absent").into());
        }
        info.source.validate()?;
        let role = match &info.source {
            ng_gateway_domain::domain::engineering::AssetSource::Nsd { identity, .. } => {
                identity.role()
            }
            _ => return Err(EngineeringError::Integrity("namespace source role is absent").into()),
        };
        let cached = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
            cache.tick = cache.tick.saturating_add(1);
            let tick = cache.tick;
            cache
                .entries
                .get_mut(&info.digest)
                .map(|entry| {
                    if entry.source != info.source {
                        return Err(EngineeringError::Integrity(
                            "cached source provenance differs from catalog",
                        ));
                    }
                    entry.tick = tick;
                    Ok(Arc::clone(&entry.graph))
                })
                .transpose()?
        };
        let was_cached = cached.is_some();
        let model = if let Some(graph) = cached {
            self.verify_original(job, info, cancelled, deadline).await?;
            graph.downcast_arc::<ng_gateway_sdk::engineering::Compiled<ng_proto_iec61850::nsd::Document>>()
                .map_err(|_| EngineeringError::Integrity("cached source is not an NSD namespace"))?
        } else {
            let reservation = self.reserve_model(self.settings.max_model_bytes)?;
            let store = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
            let checked = info.clone();
            let (bytes, reservation) = job
                .blocking(&self.runtime, &self.original, reservation, move |_| {
                    store.read(&checked)
                })
                .await?;
            let bytes = bytes?;
            let input_limit = bytes.len();
            self.check(cancelled, deadline)?;
            self.namespace_source(
                job,
                (Bytes::from(bytes), reservation),
                role,
                input_limit,
                cancelled,
                deadline,
            )
            .await?
            .1
        };
        let matches = match &info.source {
            ng_gateway_domain::domain::engineering::AssetSource::Nsd {
                schema, identity, ..
            } => {
                model.model().format().identifier() == schema
                    && ng_gateway_sdk::engineering::NsdIdentity::from(NamespaceFacts(
                        model.model().identity(),
                    )) == *identity
            }
            _ => false,
        };
        if !matches {
            return Err(EngineeringError::Integrity(
                "NSD original and durable namespace coordinates differ",
            )
            .into());
        }
        if !was_cached {
            self.cache_graph(info, Arc::clone(&model))?;
        }
        self.check(cancelled, deadline)?;
        Ok(model)
    }
}

/// Dropping an HTTP observer cancels its owned job without dropping worker handles.
struct CallerWait {
    cancelled: CancellationToken,
}
impl Drop for CallerWait {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

#[async_trait]
impl Engineering for EngineeringService {
    fn status(&self) -> EngineeringStatus {
        EngineeringStatus {
            document_import_available: self.assets.is_some()
                && !self.stopping.load(Ordering::Acquire),
            store_available: self.assets.is_some() && !self.stopping.load(Ordering::Acquire),
            scl_import_available: self.validator.is_some()
                && !self.stopping.load(Ordering::Acquire),
            nsd_import_available: self.validator.is_some()
                && !self.stopping.load(Ordering::Acquire),
            mms_capture_available: self.assets.is_some()
                && self.capabilities.get().is_some()
                && !self.stopping.load(Ordering::Acquire),
            goose_source_plan_available: self.assets.is_some()
                && self.validator.is_some()
                && !self.stopping.load(Ordering::Acquire),
            unavailable_reason: self.unavailable_reason.clone(),
            max_input_bytes: self.settings.max_input_bytes,
            max_jobs: self.settings.max_jobs,
            max_page_nodes: self.settings.max_preview_page,
            max_browse_bytes: self.settings.max_browse_bytes,
            max_mapping_points: self.settings.max_mapping_points,
            max_mapping_bytes: self.settings.max_mapping_bytes,
            max_source_bytes: self.settings.max_source_bytes,
            max_source_work: self.settings.max_source_work,
        }
    }
    fn record_original_file_limit_refusal(&self) {
        self.quota.refuse_asset_file_size();
    }
    async fn capture_mms(
        &self,
        request: RequestInput<CaptureRequest>,
        principal: AuthenticatedPrincipal,
        deadline: std::time::Instant,
    ) -> RequestInput<NGResult<AssetInfo>> {
        let deadline = request
            .origin()
            .deadline()
            .map_or(deadline, |original| original.min(deadline));
        let capabilities = match self.capabilities.get() {
            Some(capabilities) => Arc::clone(capabilities),
            None => return request.map(|_| Err(NGError::ServiceUnavailable)),
        };
        let authorized =
            tokio::time::timeout_at(deadline.into(), self.authorize_import(&principal))
                .await
                .map_err(|_| NGError::from(EngineeringError::Deadline))
                .and_then(|value| value);
        if let Err(error) = authorized {
            return request.map(|_| Err(error));
        }
        self.submit_input(
            request.map(|request| Work::Capture {
                request,
                principal,
                capabilities,
            }),
            Some(deadline.into()),
        )
        .await
        .map(|reply| match reply? {
            Reply::Import(info) => Ok(info),
            _ => Err(NGError::InvalidStateError(
                "captured engineering reply kind mismatch".into(),
            )),
        })
    }
    async fn import_scl(
        &self,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo> {
        if bytes.is_empty() || bytes.len() > self.settings.max_input_bytes {
            return Err(EngineeringError::Capacity("original XML bytes").into());
        }
        let deadline = Instant::now() + Duration::from_millis(self.settings.request_timeout_ms);
        timeout_at(deadline, self.authorize_import(&principal))
            .await
            .map_err(|_| EngineeringError::Deadline)??;
        match self
            .submit(Work::Import { bytes, principal }, Some(deadline))
            .await?
        {
            Reply::Import(info) => Ok(info),
            _ => Err(NGError::InvalidStateError(
                "engineering reply kind mismatch".into(),
            )),
        }
    }
    async fn import_nsd(
        &self,
        role: ng_gateway_sdk::engineering::NsdRole,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo> {
        if bytes.is_empty() || bytes.len() > self.settings.max_input_bytes {
            return Err(EngineeringError::Capacity("original NSD bytes").into());
        }
        let deadline = Instant::now() + Duration::from_millis(self.settings.request_timeout_ms);
        timeout_at(deadline, self.authorize_import(&principal))
            .await
            .map_err(|_| EngineeringError::Deadline)??;
        match self
            .submit(
                Work::Nsd {
                    role,
                    bytes,
                    principal,
                },
                Some(deadline),
            )
            .await?
        {
            Reply::Import(info) => Ok(info),
            _ => Err(NGError::InvalidStateError(
                "NSD ingestion reply kind mismatch".into(),
            )),
        }
    }
    async fn import_document(
        &self,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo> {
        if bytes.is_empty() || bytes.len() > self.settings.max_input_bytes {
            return Err(EngineeringError::Capacity("supporting document bytes").into());
        }
        let deadline = Instant::now() + Duration::from_millis(self.settings.request_timeout_ms);
        timeout_at(deadline, self.authorize_import(&principal))
            .await
            .map_err(|_| EngineeringError::Deadline)??;
        match self
            .submit(Work::Document { bytes, principal }, Some(deadline))
            .await?
        {
            Reply::Import(info) => Ok(info),
            _ => Err(NGError::InvalidStateError(
                "supporting document reply kind mismatch".into(),
            )),
        }
    }
    async fn asset_info(&self, digest: AssetDigest) -> NGResult<AssetInfo> {
        match self.submit(Work::Info { digest }, None).await? {
            Reply::Info(info) => Ok(info),
            _ => Err(NGError::InvalidStateError(
                "asset metadata reply kind mismatch".into(),
            )),
        }
    }
    async fn preview(
        &self,
        digest: AssetDigest,
        offset: usize,
        limit: usize,
    ) -> NGResult<EngineeringOutput<AssetPreview>> {
        match self
            .submit(
                Work::Preview {
                    digest,
                    offset,
                    limit,
                },
                None,
            )
            .await?
        {
            Reply::Preview(preview) => Ok(preview),
            _ => Err(NGError::InvalidStateError(
                "engineering reply kind mismatch".into(),
            )),
        }
    }
    async fn compile_mapping(
        &self,
        digest: AssetDigest,
        request: RequestInput<MappingRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<MappingPreview>>> {
        self.submit_input(
            request.map(|request| Work::Mapping { digest, request }),
            None,
        )
        .await
        .map(|reply| match reply? {
            Reply::Mapping(page) => Ok(page),
            _ => Err(NGError::InvalidStateError(
                "engineering reply kind mismatch".into(),
            )),
        })
    }
    async fn original(&self, digest: AssetDigest) -> NGResult<EngineeringOriginal> {
        match self
            .submit(
                Work::Original {
                    digest,
                    max_bytes: self.max_original_output_bytes,
                },
                None,
            )
            .await?
        {
            Reply::Original(bytes) => Ok(bytes),
            _ => Err(NGError::InvalidStateError(
                "engineering reply kind mismatch".into(),
            )),
        }
    }
    async fn browse(
        &self,
        digest: AssetDigest,
        request: RequestInput<BrowseRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<BrowsePage>>> {
        self.submit_input(
            request.map(|request| Work::Browse { digest, request }),
            None,
        )
        .await
        .map(|reply| match reply? {
            Reply::Browse(page) => Ok(page),
            _ => Err(NGError::InvalidStateError(
                "engineering reply kind mismatch".into(),
            )),
        })
    }
    async fn compare(
        &self,
        request: RequestInput<ComparisonRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<ComparisonPage>>> {
        self.submit_input(request.map(Work::Comparison), None)
            .await
            .map(|reply| match reply? {
                Reply::Comparison(page) => Ok(*page),
                _ => Err(NGError::InvalidStateError(
                    "engineering comparison reply kind mismatch".into(),
                )),
            })
    }
    async fn plan_goose_source(
        &self,
        request: RequestInput<SourceRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<SourcePlan>>> {
        self.submit_input(request.map(Work::GooseSource), None)
            .await
            .map(|reply| match reply? {
                Reply::GooseSource(page) => Ok(*page),
                _ => Err(NGError::InvalidStateError(
                    "GOOSE source-plan reply kind mismatch".into(),
                )),
            })
    }
}

#[async_trait]
impl ng_gateway_sdk::engineering::Originals for EngineeringService {
    async fn read(
        &self,
        digest: AssetDigest,
        context: ng_gateway_sdk::engineering::ReadContext,
    ) -> ng_gateway_sdk::error::DriverResult<ng_gateway_sdk::engineering::Original> {
        TokioContext::new(async {
            if context.cancel.is_cancelled() || context.max_bytes == 0 { return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable); }
            let reply = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable),
                reply = self.submit(Work::Original { digest, max_bytes: context.max_bytes }, Some(context.deadline.into())) => reply.map_err(source_read_error)?,
            };
            let Reply::Original(original) = reply else { return Err(ng_gateway_sdk::error::DriverError::ExecutionError("source original reply kind mismatch".into())); };
            let provenance = source_provenance(original.source).map_err(source_read_error)?;
            Ok(ng_gateway_sdk::engineering::Original::new(digest, provenance, original.bytes))
        }, self.runtime.clone()).await
    }
    async fn compile(
        &self,
        job: Box<dyn ng_gateway_sdk::engineering::Compilation>,
        deadline: std::time::Instant,
        cancel: CancellationToken,
    ) -> ng_gateway_sdk::error::DriverResult<Arc<ng_gateway_sdk::engineering::CompilationOutput>>
    {
        TokioContext::new(async {
            if cancel.is_cancelled() {
                return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable);
            }
            if std::time::Instant::now() >= deadline {
                return Err(ng_gateway_sdk::error::DriverError::Timeout(Duration::ZERO));
            }
            let reply = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable),
                reply = self.submit(Work::Compilation(job), Some(deadline.into())) => reply.map_err(source_read_error)?,
            };
            match reply {
                Reply::Compilation(result) => result,
                _ => Err(ng_gateway_sdk::error::DriverError::ExecutionError("native source compilation reply kind mismatch".into())),
            }
        }, self.runtime.clone()).await
    }

    async fn model_input(
        &self,
        digest: AssetDigest,
        context: ReadContext,
    ) -> DriverResult<ModelInput> {
        TokioContext::new(async {
            if context.cancel.is_cancelled() {
                return Err(DriverError::ServiceUnavailable);
            }
            let work = Work::ModelInput {
                digest, max_bytes: context.max_bytes, max_model_bytes: context.max_model_bytes,
            };
            let reply = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                reply = self.submit(work, Some(context.deadline.into())) => reply.map_err(source_read_error)?,
            };
            match reply {
                Reply::ModelInput(source) => Ok(source),
                _ => Err(DriverError::ExecutionError("model source reply kind mismatch".into())),
            }
        }, self.runtime.clone()).await
    }
}

/// Host cache inspection exercises the management graph owner in regressions.
#[cfg(test)]
pub(super) struct InspectedModel {
    pub digest: AssetDigest,
    pub provenance: ng_gateway_sdk::engineering::Provenance,
    pub graph: Arc<dyn ng_gateway_sdk::engineering::Graph>,
    pub declarations: DeclarationSource,
}

#[cfg(test)]
impl EngineeringService {
    pub(super) async fn inspect_model(
        &self,
        digest: AssetDigest,
        context: ng_gateway_sdk::engineering::ReadContext,
    ) -> ng_gateway_sdk::error::DriverResult<InspectedModel> {
        TokioContext::new(async {
            if context.cancel.is_cancelled() { return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable); }
            let reply = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable),
                reply = self.submit(Work::InspectModel { digest, max_bytes: context.max_bytes, max_model_bytes: context.max_model_bytes }, Some(context.deadline.into())) => reply.map_err(source_read_error)?,
            };
            match reply {
                Reply::InspectedModel(source) => Ok(source),
                _ => Err(ng_gateway_sdk::error::DriverError::ExecutionError("compiled source reply kind mismatch".into())),
            }
        }, self.runtime.clone()).await
    }
}

/// Keep source admission/time/integrity failures distinct at the native boundary.
fn source_read_error(error: NGError) -> ng_gateway_sdk::error::DriverError {
    match error {
        NGError::Engineering(EngineeringError::Capacity(resource)) => {
            ng_gateway_sdk::error::DriverError::ResourceExhausted {
                resource: resource.into(),
            }
        }
        NGError::Engineering(EngineeringError::Deadline) => {
            ng_gateway_sdk::error::DriverError::Timeout(Duration::ZERO)
        }
        NGError::Engineering(
            EngineeringError::Stopping | EngineeringError::ValidatorUnavailable(_),
        ) => ng_gateway_sdk::error::DriverError::ServiceUnavailable,
        NGError::Engineering(EngineeringError::NotFound | EngineeringError::Integrity(_)) => {
            ng_gateway_sdk::error::DriverError::ValidationError(error.to_string())
        }
        other => ng_gateway_sdk::error::DriverError::ExecutionError(other.to_string()),
    }
}

/// Convert immutable catalog provenance without promoting a document or inferring an edition.
fn source_provenance(
    source: ng_gateway_domain::domain::engineering::AssetSource,
) -> NGResult<ng_gateway_sdk::engineering::Provenance> {
    source.validate()?;
    Ok(match source {
        ng_gateway_domain::domain::engineering::AssetSource::Document {} => {
            ng_gateway_sdk::engineering::Provenance::Document
        }
        ng_gateway_domain::domain::engineering::AssetSource::Scl { profile, .. } => {
            ng_gateway_sdk::engineering::Provenance::Scl { profile }
        }
        ng_gateway_domain::domain::engineering::AssetSource::Nsd {
            schema, identity, ..
        } => ng_gateway_sdk::engineering::Provenance::Nsd { schema, identity },
        ng_gateway_domain::domain::engineering::AssetSource::Mms {
            channel_id,
            configuration_revision,
            capture_id,
            configuration_epoch,
            association_epoch,
            started_at,
            completed_at,
            declarations,
        } => ng_gateway_sdk::engineering::Provenance::Mms {
            channel_id,
            configuration_revision: configuration_revision.into(),
            capture_id,
            configuration_epoch: configuration_epoch
                .parse::<u64>()
                .map_err(|_| EngineeringError::Integrity("invalid source configuration epoch"))?,
            association_epoch: association_epoch
                .parse::<u64>()
                .map_err(|_| EngineeringError::Integrity("invalid source association epoch"))?,
            started_at,
            completed_at,
            declarations,
        },
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/engineering/goose_service.rs"]
mod goose_source_tests;

#[cfg(test)]
#[path = "../../../tests/unit/engineering/native_compilation.rs"]
mod native_compilation_tests;

#[cfg(test)]
#[path = "../../../tests/unit/engineering/native_original.rs"]
mod native_original;

#[cfg(test)]
#[path = "../../../tests/unit/engineering/nsd_service.rs"]
mod nsd_service_tests;

#[cfg(test)]
mod commit_tests {
    use super::{EngineeringService, Job, Source, SourceCommit, SourceOwner};
    use async_trait::async_trait;
    use bytes::Bytes;
    use ng_gateway_domain::{
        authentication::{AuthenticationAuthority, AuthorizationDecision, Permission},
        error::{NGError, NGResult},
        ports::capability::{CapabilityBinding, CapabilityInvocation},
        settings::EngineeringSettings,
    };
    use ng_proto_iec61850::scl::Limits;
    use sea_orm::ConnectionTrait;
    use std::{
        error::Error,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use tokio::{runtime::Handle, time::Instant};
    use tokio_util::sync::CancellationToken;

    struct CommitBinding {
        checks: AtomicUsize,
        fail_on: usize,
    }
    #[async_trait]
    impl CapabilityBinding for CommitBinding {
        fn configuration_revision(&self) -> u64 {
            1
        }
        async fn verify(&self) -> NGResult<AuthorizationDecision> {
            Err(NGError::ServiceUnavailable)
        }
        fn check_runtime(&self) -> NGResult<()> {
            let check = self.checks.fetch_add(1, Ordering::AcqRel) + 1;
            if check == self.fail_on {
                return Err(NGError::ConfigurationConflict(
                    "fixture replaced captured runtime".into(),
                ));
            }
            Ok(())
        }
        async fn admit(&self, _: String) -> NGResult<Box<dyn CapabilityInvocation>> {
            Err(NGError::ServiceUnavailable)
        }
    }
    #[tokio::test]
    async fn source_commit_rechecks_persistent_session_and_rolls_back_runtime_change_after_insert(
    ) -> Result<(), Box<dyn Error>> {
        for (logout, fail_on) in [(true, 0), (false, 3)] {
            let auth = crate::auth::tests::Fixture::new().await?;
            let principal = auth.ready().await?;
            let directory = tempfile::tempdir()?;
            let settings = EngineeringSettings {
                asset_dir: directory.path().join("sources"),
                ..EngineeringSettings::default()
            };
            let service = EngineeringService::new(
                settings,
                auth.asset_reader(),
                auth.capture_store(),
                Handle::current(),
                std::sync::Arc::clone(&auth.service) as std::sync::Arc<dyn AuthenticationAuthority>,
                auth.original_runtime.clone(),
            )
            .await?;
            let decision = auth
                .service
                .authorize(
                    principal.user_id,
                    principal.credential_generation,
                    &Permission::AnyRole(vec![
                        ng_gateway_domain::rbac::SYSTEM_ADMIN_ROLE_CODE.into()
                    ]),
                )
                .await?;
            if logout {
                auth.service.logout(&principal).await?;
            }
            let binding = CommitBinding {
                checks: AtomicUsize::new(0),
                fail_on,
            };
            let bytes = include_bytes!(
                "../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
            );
            let source = Source::parse_scl(Bytes::copy_from_slice(bytes), Limits::default())?;
            let digest = source.digest;
            let deadline =
                Instant::now() + Duration::from_millis(service.settings.request_timeout_ms);
            let result = service
                .persist(
                    &mut Job::admit(&service.jobs, None)?,
                    SourceOwner {
                        source,
                        _model: None,
                        _source_admission: None,
                    },
                    &CancellationToken::new(),
                    deadline,
                    SourceCommit {
                        binding: Some(&binding),
                        principal: &principal,
                        policy_revision: decision.policy_revision,
                    },
                )
                .await;
            let expected = if logout {
                matches!(&result, Err(NGError::Authentication(_)))
            } else {
                matches!(&result, Err(NGError::ConfigurationConflict(_)))
            };
            assert!(
                expected,
                "Unexpected source commit result with logout={logout}: {result:?}"
            );
            assert_eq!(
                binding.checks.load(Ordering::Acquire),
                if logout { 1 } else { 3 }
            );
            assert_eq!(auth.asset_reader().usage().await?, (0, 0));
            assert!(!directory
                .path()
                .join("sources")
                .join(format!("{digest}.source"))
                .exists());
            service.shutdown().await?;
            auth.service.stop().await?;
        }
        Ok(())
    }

    /// Both opaque imports and duplicate originals require a live durable session at commit.
    #[tokio::test]
    async fn imports_and_duplicate_originals_reject_logout_and_stale_policy_at_source_commit(
    ) -> Result<(), Box<dyn Error>> {
        for document in [false, true] {
            for duplicate in [false, true] {
                for logout in [false, true] {
                    let auth = crate::auth::tests::Fixture::new().await?;
                    let principal = auth.ready().await?;
                    let directory = tempfile::tempdir()?;
                    let settings = EngineeringSettings {
                        asset_dir: directory.path().join("sources"),
                        ..EngineeringSettings::default()
                    };
                    let service = EngineeringService::new(
                        settings,
                        auth.asset_reader(),
                        auth.capture_store(),
                        Handle::current(),
                        std::sync::Arc::clone(&auth.service)
                            as std::sync::Arc<dyn AuthenticationAuthority>,
                        auth.original_runtime.clone(),
                    )
                    .await?;
                    let source = if document {
                        Source::document(
                            Bytes::from_static(b"opaque laboratory material"),
                            Limits::default(),
                        )?
                    } else {
                        Source::parse_scl(Bytes::from_static(include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd")), Limits::default())?
                    };
                    let digest = source.digest;
                    let decision = service.authorize_import(&principal).await?;
                    if duplicate {
                        service.persist(&mut Job::admit(&service.jobs, None)?, SourceOwner { source: if document { Source::document(Bytes::from_static(b"opaque laboratory material"), Limits::default())? } else { Source::parse_scl(Bytes::from_static(include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd")), Limits::default())? }, _model: None, _source_admission: None }, &CancellationToken::new(), Instant::now()+Duration::from_secs(3), SourceCommit { binding: None, principal: &principal, policy_revision: decision.policy_revision }).await?;
                    }
                    if logout {
                        auth.service.logout(&principal).await?;
                    } else {
                        auth.db
                            .execute_raw(sea_orm::Statement::from_string(
                                sea_orm::DatabaseBackend::Sqlite,
                                "UPDATE auth_policy_state SET revision=revision+1 WHERE id=1",
                            ))
                            .await?;
                    }
                    let result = service
                        .persist(
                            &mut Job::admit(&service.jobs, None)?,
                            SourceOwner {
                                source,
                                _model: None,
                                _source_admission: None,
                            },
                            &CancellationToken::new(),
                            Instant::now() + Duration::from_secs(3),
                            SourceCommit {
                                binding: None,
                                principal: &principal,
                                policy_revision: decision.policy_revision,
                            },
                        )
                        .await;
                    assert!(
                        matches!(result, Err(NGError::Authentication(_))),
                        "document={document}, duplicate={duplicate}, logout={logout}"
                    );
                    assert_eq!(auth.asset_reader().usage().await?.0, u64::from(duplicate));
                    assert_eq!(
                        directory
                            .path()
                            .join("sources")
                            .join(format!("{digest}.source"))
                            .exists(),
                        duplicate
                    );
                    service.shutdown().await?;
                    auth.service.stop().await?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod output_retirement_tests {
    use super::*;

    /// Actual response serialization retires DTOs before shrinking its logical page credit.
    #[test]
    fn page_encoding_retains_credits() -> NGResult<()> {
        #[derive(serde::Serialize)]
        struct Envelope<'a, T> {
            code: u16,
            message: &'static str,
            data: &'a T,
        }

        struct ObservedPage {
            /// Logical page credit must remain held through DTO destruction.
            pool: Arc<Semaphore>,
            /// Observe physical DTO retirement independently of native byte aliases.
            drops: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl serde::Serialize for ObservedPage {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str("semantic page")
            }
        }
        impl Drop for ObservedPage {
            fn drop(&mut self) {
                assert_eq!(self.pool.available_permits(), 0);
                self.drops.fetch_add(1, Ordering::AcqRel);
            }
        }
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let output = crate::request_input_fixture::output(&original)?;
        let baseline = original.used_bytes();
        let total = PageReservation::pool_capacity(4096, 1)?;
        let pool = Arc::new(Semaphore::new(total));
        let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let page = EngineeringOutput::new(
            ObservedPage {
                pool: Arc::clone(&pool),
                drops: Arc::clone(&drops),
            },
            Box::new(PageReservation::new(&pool, 4096, "fixture page")?),
        );
        let bytes = output.clone().sync_scope(|| {
            let encoded = page.encode_json(&Envelope {
                code: 0,
                message: "success",
                data: &page.page,
            })?;
            page.into_body(encoded)
        })?;
        assert_eq!(
            bytes.as_ref(),
            br#"{"code":0,"message":"success","data":"semantic page"}"#
        );
        assert_eq!(drops.load(Ordering::Acquire), 1);
        let retained = original.used_bytes();
        assert!(retained > baseline);
        let alias = bytes.clone();
        drop(bytes);
        assert_eq!(original.used_bytes(), retained);
        assert!(PageReservation::new(&pool, 4096, "blocked page").is_err());
        drop(alias);
        assert_eq!(pool.available_permits(), total);
        assert_eq!(original.used_bytes(), baseline);
        drop(output);
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }

    #[test]
    fn full_size_single_job_output_keeps_payload_credit_until_last_alias_and_recovers(
    ) -> NGResult<()> {
        let payload = 1024;
        let total = PageReservation::pool_capacity(payload, 1)?;
        let pool = Arc::new(Semaphore::new(total));
        let reservation = PageReservation::new(&pool, payload, "fixture output")?;
        assert_eq!(reservation.capacity(), payload);
        assert_eq!(pool.available_permits(), 0);
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let output = crate::request_input_fixture::output(&original)?;
        let mut bytes = OutputBuffer::new(output)?;
        std::io::Write::write_all(&mut bytes, &vec![7; payload])?;
        let body = Box::new(reservation).into_body(bytes)?;
        assert_eq!(body.len(), payload);
        let alias = body.clone();
        drop(body);
        assert_eq!(pool.available_permits(), 0);
        assert!(PageReservation::new(&pool, payload, "fixture output").is_err());
        drop(alias);
        assert_eq!(pool.available_permits(), total);
        drop(PageReservation::new(&pool, payload, "fixture output")?);
        assert_eq!(pool.available_permits(), total);
        Ok(())
    }

    /// Keep the observed page reservation through encoding and the last response alias.
    #[tokio::test]
    async fn original_page_pool_measures_live_encoded_aliases_and_exact_refusals(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let auth = crate::auth::tests::Fixture::new().await?;
        let workspace = tempfile::tempdir()?;
        let settings = EngineeringSettings {
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            asset_dir: workspace.path().join("assets"),
            max_jobs: 1,
            max_preview_page: 2,
            max_browse_bytes: 4096,
            ..EngineeringSettings::default()
        };
        let service = EngineeringService::new(
            settings,
            auth.asset_reader(),
            auth.capture_store(),
            Handle::current(),
            Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
            auth.original_runtime.clone(),
        )
        .await?;
        let first = service.quota_snapshot()?;
        assert_eq!(first.max_preview_page, QuotaAmount(2));
        assert_eq!(first.max_browse_bytes, QuotaAmount(4096));
        assert_eq!(first.page_output_bytes.used, QuotaAmount(0));

        let reservation = service.reserve_page()?;
        let held = service.quota_snapshot()?;
        assert_eq!(held.page_output_bytes.used, QuotaAmount(4096));
        assert_eq!(held.page_output_bytes.peak, QuotaAmount(4096));
        assert_eq!(held.page_output_bytes.available, QuotaAmount(0));
        assert!(matches!(
            service.reserve_page(),
            Err(EngineeringError::Capacity(
                "retained engineering page bytes"
            ))
        ));

        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let output = crate::request_input_fixture::output(&original)?;
        let mut encoded = OutputBuffer::new(output)?;
        std::io::Write::write_all(&mut encoded, b"page")?;
        let body = Box::new(reservation).into_body(encoded)?;
        let alias = body.clone();
        drop(body);
        let retained = service.quota_snapshot()?;
        assert_eq!(retained.page_output_bytes.used, QuotaAmount(4));
        assert_eq!(retained.page_output_bytes.available, QuotaAmount(4092));
        assert_eq!(retained.page_output_bytes.peak, QuotaAmount(4096));
        assert!(matches!(
            service.reserve_page(),
            Err(EngineeringError::Capacity(
                "retained engineering page bytes"
            ))
        ));
        drop(alias);
        let recovered = service.quota_snapshot()?;
        assert_eq!(recovered.page_output_bytes.used, QuotaAmount(0));
        assert_eq!(recovered.page_output_bytes.available, QuotaAmount(4096));
        assert_eq!(recovered.page_output_bytes.peak, QuotaAmount(4096));
        assert_eq!(recovered.refused_page_output_bytes, QuotaAmount(2));
        assert_eq!(recovered.refused_page_items, QuotaAmount(0));
        drop(service.reserve_page()?);
        service.shutdown().await?;
        auth.service.stop().await?;
        Ok(())
    }

    #[test]
    fn output_pool_preserves_all_declared_full_payload_jobs_and_rejects_layout_overflow(
    ) -> NGResult<()> {
        let payload = 512;
        let jobs = 3;
        let total = PageReservation::pool_capacity(payload, jobs)?;
        let pool = Arc::new(Semaphore::new(total));
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let output = crate::request_input_fixture::output(&original)?;
        let mut bodies = Vec::new();
        for _ in 0..jobs {
            let mut bytes = OutputBuffer::new(output.clone())?;
            std::io::Write::write_all(&mut bytes, &vec![5; payload])?;
            bodies.push(
                Box::new(PageReservation::new(&pool, payload, "fixture outputs")?)
                    .into_body(bytes)?,
            );
        }
        assert_eq!(pool.available_permits(), 0);
        assert!(PageReservation::new(&pool, payload, "fixture outputs").is_err());
        drop(bodies);
        assert_eq!(pool.available_permits(), total);
        assert!(PageReservation::pool_capacity(usize::MAX, 1).is_err());
        assert!(PageReservation::pool_capacity(payload, usize::MAX).is_err());
        Ok(())
    }
}

#[cfg(test)]
impl EngineeringService {
    /// Bind the actual typed receiver to the fixture's existing original process domain.
    pub(crate) async fn compile_mapping_fixture(
        &self,
        digest: AssetDigest,
        request: MappingRequest,
    ) -> NGResult<EngineeringOutput<MappingPreview>> {
        let input = crate::request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        Engineering::compile_mapping(self, digest, input)
            .await
            .into_parts()
            .value
    }
    /// Bind the actual typed receiver to the fixture's existing original process domain.
    pub(crate) async fn browse_fixture(
        &self,
        digest: AssetDigest,
        request: BrowseRequest,
    ) -> NGResult<EngineeringOutput<BrowsePage>> {
        let input = crate::request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        Engineering::browse(self, digest, input)
            .await
            .into_parts()
            .value
    }

    /// Bind the actual typed receiver to the fixture's existing original process domain.
    pub(crate) async fn plan_goose_source_fixture(
        &self,
        request: SourceRequest,
    ) -> NGResult<EngineeringOutput<SourcePlan>> {
        let input = crate::request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        Engineering::plan_goose_source(self, input)
            .await
            .into_parts()
            .value
    }
    /// Exercise real preparation ownership without constructing a synthetic HTTP transport.
    pub(crate) async fn prepare_publication_fixture(
        &self,
        digest: AssetDigest,
        request: PublicationRequest,
        coordinator: Arc<ConfigurationCoordinator>,
    ) -> NGResult<PreparedPublication> {
        let input = crate::request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        self.prepare_publication(digest, input, coordinator)
            .await
            .into_parts()
            .value
    }
}
