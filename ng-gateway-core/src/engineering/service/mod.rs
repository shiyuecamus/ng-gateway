//! Owned offline ingestion jobs; complete validation precedes durable publication.

mod admission;
mod ingestion;
mod inspection;
mod jobs;
mod models;
mod originals;
mod publication;

use crate::{
    configuration::{publication::PreparedPublication, ConfigurationCoordinator},
    engineering::{
        assets::Assets,
        capture::{self, Acquisition, CaptureJob, Origin, Reader},
        input::{diagnostic, Source},
        quota_meter::{EngineeringJobQuota, EngineeringPermit, EngineeringQuotaMeter},
        validator::SchemaValidator,
    },
};
use admission::PageReservation;
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority},
    domain::{
        commissioning::{
            self,
            iec61850::{Project, Worksheet},
        },
        engineering::{
            AssetInfo, AssetPreview, AssetSource, BrowsePage, BrowseRequest, ComparisonPage,
            ComparisonRequest, EngineeringOriginal, EngineeringStatus, MappingPreview,
            MappingRequest,
        },
        engineering_goose::{SourcePlan, SourceRequest},
        engineering_publication::{IedContractRecord, PublicationRequest},
        ied_contract::CapturedDeclarations,
    },
    error::{auth::AuthError, engineering::EngineeringError, NGError, NGResult},
    lifecycle::StartupContext,
    ports::{
        commissioning::Stored,
        engineering::{Engineering, EngineeringBodyReservation, EngineeringOutput},
        engineering_publication::{
            CaptureBinding, EngineeringAssetReader, EngineeringCaptureStore,
        },
    },
    settings::{EngineeringAssetQuotaLimits, EngineeringSettings},
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_runtime::admission::{task::TaskSet, ByteBudget};
use ng_gateway_sdk::{
    engineering::{
        model_input::ModelInput, AssetDigest, Compilation, CompilationOutput, Graph, NsdRole,
    },
    error::DriverResult,
};
use ng_proto_iec61850::scl::Limits;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::{Duration, Instant as TimeInstant},
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{Mutex, Semaphore},
    time::{self, timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;

/// One logical job keeps its original HTTP input before releasing its count slot.
struct JobAuthority {
    _input: Option<InputRetention>,
    _permit: EngineeringPermit,
}

/// Sequential native stages transfer this authority instead of leaving it in a waiter.
struct Job {
    authority: Option<JobAuthority>,
}

/// Parsed source data retires before the compiled model reservation which also covers it.
struct SourceOwner {
    source: Source,
    _model: Option<Arc<dyn Graph>>,
    // NSD construction credit remains with its source until that source is destroyed.
    _source_admission: Option<EngineeringPermit>,
}

impl AsRef<Source> for SourceOwner {
    fn as_ref(&self) -> &Source {
        &self.source
    }
}

/// Per-entry tick is cache recency only, never a protocol/source clock.
struct CacheEntry {
    /// Exact validated provenance is bounded by the source contract and cache entry count.
    source: AssetSource,
    /// Shared immutable graph holds its own model reservation.
    graph: Arc<dyn Graph>,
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
        role: NsdRole,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    },
    Comparison(ComparisonRequest),
    /// Both actual source roles and every complete type are required before returning a plan.
    GooseSource(SourceRequest),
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
    /// Native synchronous compilation shares this owner's CPU and retained model admission.
    Compilation(Box<dyn Compilation>),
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
    binding: Option<Arc<dyn CaptureBinding>>,
    principal: &'a AuthenticatedPrincipal,
    policy_revision: i64,
}

/// Typed host response, with no dynamic protocol-driver factory dependency.
enum Reply {
    /// Preserve native compiler errors independently of host storage/task failures.
    Compilation(DriverResult<Arc<CompilationOutput>>),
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

/// Host service owns every job, isolated XSD worker and catalog/file publication fence.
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
    stopping: Arc<AtomicBool>,
    /// All owned workers inherit cancellation from this root.
    stopped: CancellationToken,
}

impl EngineeringService {
    /// Assemble real availability before accepting HTTP imports; no driver is loaded.
    pub(crate) async fn prepare(
        startup: &StartupContext,
        settings: EngineeringSettings,
        asset_reader: Arc<dyn EngineeringAssetReader>,
        capture_store: Arc<dyn EngineeringCaptureStore>,
        runtime: Handle,
        authentication: Arc<dyn AuthenticationAuthority>,
        original: ByteBudget,
    ) -> NGResult<Arc<Self>> {
        startup.check()?;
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
        startup.check()?;
        let quota = Arc::new(EngineeringQuotaMeter::new());
        let (assets, validator, unavailable_reason) = match store {
            Ok(store) => {
                let assets = Arc::new(store);
                let initialized = async {
                    let validator = SchemaValidator::new(settings.clone(), Arc::clone(&quota))?;
                    validator.probe(startup).await?;
                    Ok::<_, EngineeringError>(validator)
                }
                .await;
                // The probe has retired its pipes and child. A revoked startup
                // is a process interruption, never ordinary validator degradation.
                startup.check()?;
                match initialized {
                    Ok(validator) => (Some(assets), Some(Arc::new(validator)), None),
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
            stopping: Arc::new(AtomicBool::new(false)),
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

    /// Runs under the issuing commissioning worker. Its registry owns both session and cancellation
    /// through storage. Blocking parsing uses this service's ordinary joined admission.
    pub(crate) async fn capture_isolated<R>(&self, request: Acquisition<R>) -> NGResult<AssetInfo>
    where
        R: Reader + CaptureBinding + 'static,
    {
        let Acquisition {
            origin,
            domains,
            reader,
            principal,
            policy_revision,
            deadline,
            cancelled,
        } = request;
        let deadline = Instant::from_std(deadline);
        self.check(&cancelled, deadline)?;
        reader.check_runtime()?;
        let mut job = Job::admit(&self.jobs, None)?;
        let reservation = self.reserve_model(self.settings.max_model_bytes)?;
        let _declarations_admission = self.reserve_page()?;
        let declarations = match origin {
            Origin::Draft { .. } => CapturedDeclarations::Unrecorded {},
            Origin::Installed {
                channel_id,
                revision,
            } => {
                let current = self
                    .capture_store
                    .capture_declarations(channel_id, revision, self.settings.max_browse_bytes)
                    .await?;
                self.verify_capture_documents(&mut job, &current, &cancelled, deadline)
                    .await?;
                current
            }
        };
        let capture = capture::capture(
            reader.as_ref(),
            CaptureJob {
                origin,
                domains,
                declarations,
            },
            self.settings.max_input_bytes,
        )
        .await?;
        self.check(&cancelled, deadline)?;
        reader.check_runtime()?;
        self.verify_capture_documents(&mut job, &capture.declarations, &cancelled, deadline)
            .await?;
        let limits = self.limits();
        let (source, reservation) = job
            .blocking(&self.runtime, &self.original, reservation, move |_| {
                Source::parse_mms(capture.original, capture.metadata, limits)
            })
            .await?;
        let (source, model) = self.compile(&mut job, source?, reservation).await?;
        let decision = time::timeout_at(deadline, self.authorize_import(&principal))
            .await
            .map_err(|_| EngineeringError::Deadline)??;
        if decision.policy_revision != policy_revision {
            return Err(AuthError::Forbidden.into());
        }
        let evidence = SourceCommit {
            binding: Some(reader),
            principal: &principal,
            policy_revision,
        };
        let info = self
            .persist(&mut job, source, &cancelled, deadline, evidence)
            .await?;
        self.cache_graph(&info, model)?;
        Ok(info)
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

    /// Read an authenticated, normalized proposal without opening an MMS association or
    /// depending on driver availability. Both the parse and outbound body have bounded owners.
    pub(crate) async fn open_worksheet(
        &self,
        stored: Stored,
        deadline: TimeInstant,
    ) -> NGResult<EngineeringOutput<Worksheet>> {
        let asset = stored.reference.asset;
        self.submit_job(
            Some(deadline.into()),
            move |service, mut job, cancelled, deadline| async move {
                let output = service.reserve_mapping_output()?;
                if stored.request.len() > output.capacity() {
                    return Err(EngineeringError::Capacity("retained worksheet").into());
                }
                let (result, _stored) = job
                    .blocking(&service.runtime, &service.original, stored, |recipe| {
                        serde_json::from_str::<PublicationRequest>(&recipe.request)
                    })
                    .await?;
                if cancelled.is_cancelled() || Instant::now() >= deadline {
                    return Err(EngineeringError::Deadline.into());
                }
                let request =
                    result.map_err(|_| EngineeringError::Integrity("invalid worksheet recipe"))?;
                commissioning::check_public_config(&request.channel.connection_config)?;
                Ok(EngineeringOutput::new(
                    Worksheet { asset, request },
                    Box::new(output),
                ))
            },
        )
        .await
    }

    /// Recompile the stored recipe against its immutable originals. Retain the exact admitted input
    /// even when the HTTP confirmation disappears while a native parser still owns the job.
    pub(crate) async fn recompile_project(
        &self,
        stored: Stored,
        coordinator: Arc<ConfigurationCoordinator>,
        deadline: TimeInstant,
    ) -> NGResult<Project> {
        let digest = stored.reference.asset;
        self.submit_job(
            Some(deadline.into()),
            move |service, mut job, cancelled, deadline| async move {
                let (request, stored) = job
                    .blocking(&service.runtime, &service.original, stored, |record| {
                        serde_json::from_str::<PublicationRequest>(&record.request)
                    })
                    .await?;
                let request = request
                    .map_err(|_| EngineeringError::Integrity("invalid retained IEC proposal"))?;
                let result = service
                    .run(
                        Work::Publication {
                            digest,
                            request: Box::new(request),
                            coordinator,
                        },
                        job,
                        &cancelled,
                        deadline,
                    )
                    .await
                    .map_err(|cause| match cause {
                        NGError::Engineering(EngineeringError::NotFound(_)) => {
                            NGError::ConfigurationConflict(
                                "a reviewed IEC original is no longer available".into(),
                            )
                        }
                        other => other,
                    })?;
                let Reply::Publication(prepared) = result else {
                    return Err(
                        EngineeringError::Integrity("unexpected IEC compilation outcome").into(),
                    );
                };
                if prepared.request_json != stored.request
                    || prepared.binding != stored.reference.binding
                {
                    return Err(NGError::ConfigurationConflict(
                        "the mapped original changed since it was reviewed".into(),
                    ));
                }
                Ok(Project {
                    stored,
                    request: prepared.request,
                    mapping: prepared.mapping,
                })
            },
        )
        .await
    }

    /// Recheck the committed source and references in the existing admitted worker.
    pub(crate) async fn verify_publication_originals(
        &self,
        channel_id: i32,
        revision: u64,
        deadline: TimeInstant,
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

    /// Derive explicit pure-kernel limits from startup settings.
    fn limits(&self) -> Limits {
        Limits {
            max_input_bytes: self.settings.max_input_bytes,
            max_model_bytes: self.settings.max_model_bytes,
            ..Limits::default()
        }
    }

    /// Snapshot boot failure or a subsequently lost worker image without probing the filesystem.
    fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable_reason.as_deref().or_else(|| {
            self.validator
                .as_deref()
                .and_then(SchemaValidator::unavailable_reason)
        })
    }

    fn unavailable(&self) -> EngineeringError {
        EngineeringError::ValidatorUnavailable(
            self.unavailable_reason()
                .unwrap_or("engineering validator is not initialized")
                .to_owned(),
        )
    }

    /// Cached source graphs cannot restore authority after the boot image was lost.
    fn validator(&self) -> Result<&Arc<SchemaValidator>, EngineeringError> {
        self.validator
            .as_ref()
            .filter(|validator| validator.unavailable_reason().is_none())
            .ok_or_else(|| self.unavailable())
    }

    /// Read a validated optional record without inventing one from orphan files.
    async fn info(&self, digest: AssetDigest) -> NGResult<AssetInfo> {
        self.asset_reader
            .get(digest)
            .await?
            .ok_or_else(|| EngineeringError::NotFound("engineering asset").into())
    }
}

#[async_trait]
impl Engineering for EngineeringService {
    /// Current-contract reads retain page admission through their encoded HTTP body.
    async fn current_contract(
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
    fn status(&self) -> EngineeringStatus {
        let accepting = !self.stopping.load(Ordering::Acquire);
        let store = accepting && self.assets.is_some();
        let unavailable_reason = self.unavailable_reason().map(str::to_owned);
        let validator = accepting && self.validator.is_some() && unavailable_reason.is_none();
        EngineeringStatus {
            document_import_available: store,
            store_available: store,
            scl_import_available: validator,
            nsd_import_available: validator,
            mms_capture_available: store,
            goose_source_plan_available: store && validator,
            unavailable_reason,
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
        role: NsdRole,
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

#[cfg(all(test, target_os = "macos"))]
#[path = "../../../tests/unit/engineering/image.rs"]
mod image_tests;

#[cfg(test)]
#[path = "../../../tests/unit/engineering/commit.rs"]
mod commit_tests;

#[cfg(test)]
#[path = "../../../tests/unit/engineering/output_retirement.rs"]
mod output_retirement_tests;

#[cfg(test)]
#[path = "../../../tests/unit/engineering/isolated_service.rs"]
mod isolated_service;

#[cfg(test)]
#[path = "../../../tests/unit/engineering/transaction.rs"]
mod transaction;
