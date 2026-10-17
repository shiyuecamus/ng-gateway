//! Owned offline ingestion jobs; complete validation precedes durable publication.

use super::{
    assets::Assets,
    browse::Browser,
    capture::{self, CaptureJob},
    comparison::{Comparer, Sources as ComparisonSources},
    goose::{Input as GooseInput, NamespaceOriginal, Planner as GoosePlanner},
    input::{diagnostic, NamespaceFacts, Source},
    mapping::Mapper,
    validator::{Dialect, SchemaValidator},
};
use crate::configuration::{publication::PreparedPublication, ConfigurationCoordinator};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use ng_gateway_error::{engineering::EngineeringError, NGError, NGResult};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    domain::capability::SouthwardCapabilities,
};
use ng_gateway_models::{
    domain::engineering::{
        AssetInfo, AssetPreview, AssetSource, BrowsePage, BrowseRequest, CaptureRequest,
        ComparisonPage, ComparisonRequest, Engineering, EngineeringBodyReservation,
        EngineeringOriginal, EngineeringOutput, EngineeringStatus, MappingPreview, MappingRequest,
    },
    domain::engineering_goose::{SourcePlan, SourceRequest},
    domain::engineering_publication::{IedContractRecord, PublicationRequest},
    domain::ied_contract::CapturedDeclarations,
    settings::EngineeringSettings,
};
use ng_gateway_repository::{
    auth_identity::AuthIdentityRepository, engineering_asset::EngineeringAssetRepository,
    engineering_publication::EngineeringPublicationRepository,
};
use ng_gateway_sdk::engineering::{
    declarations::{IedContract, MAX_CONTRACT_BYTES},
    AssetDigest, CapturedDeclarationProvenance, Compiled, DeclarationSource,
};
use ng_proto_iec61850::{engineering::Model, scl::Limits};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{timeout_at, Instant},
};
use tokio_util::{context::TokioContext, sync::CancellationToken};
use tracing::debug;

/// Response-body ownership retains admission through the last transport Bytes clone.
struct RetainedContent {
    /// Exact encoded body bytes, inseparable from their admission owner.
    bytes: Box<[u8]>,
    /// Slot stays charged after the service hands the body to HTTP.
    permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for RetainedContent {
    fn as_ref(&self) -> &[u8] {
        // The output reservation is measured in bytes and remains inseparable
        // from the exposed view through every Bytes clone in the HTTP transport.
        &self.bytes[..self.permit.num_permits()]
    }
}

/// Conservative page reservation is trimmed only after the encoded body is complete.
struct PageReservation {
    permit: OwnedSemaphorePermit,
}

impl EngineeringBodyReservation for PageReservation {
    fn capacity(&self) -> usize {
        self.permit.num_permits()
    }
    fn into_body(mut self: Box<Self>, bytes: Vec<u8>) -> NGResult<Bytes> {
        let excess = self.permit.num_permits().checked_sub(bytes.len()).ok_or(
            EngineeringError::Capacity("encoded engineering response bytes"),
        )?;
        let released = self.permit.split(excess).ok_or_else(|| {
            NGError::InvalidStateError("engineering output reservation cannot be split".into())
        })?;
        drop(released);
        Ok(Bytes::from_owner(RetainedContent {
            bytes: bytes.into_boxed_slice(),
            permit: self.permit,
        }))
    }
}

/// Per-entry tick is cache recency only, never a protocol/source clock.
struct CacheEntry {
    /// Exact validated provenance is bounded by the source contract and cache entry count.
    source: ng_gateway_models::domain::engineering::AssetSource,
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
        capabilities: Arc<dyn SouthwardCapabilities>,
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
    /// A native compiler obtains canonical graphs only from verified durable sources.
    ModelSource {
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
    binding: Option<&'a dyn ng_gateway_models::domain::capability::CapabilityBinding>,
    principal: &'a AuthenticatedPrincipal,
    policy_revision: i64,
}

/// Typed host response, with no dynamic protocol-driver factory dependency.
enum Reply {
    ModelSource(ng_gateway_sdk::engineering::ModelSource),
    /// Preserve native compiler errors independently of host storage/task failures.
    Compilation(
        ng_gateway_sdk::error::DriverResult<Arc<ng_gateway_sdk::engineering::CompilationOutput>>,
    ),
    /// Committed metadata is independent of a compiled model.
    Info(AssetInfo),
    Contract(Box<EngineeringOutput<Option<IedContractRecord>>>),
    Import(AssetInfo),
    Preview(EngineeringOutput<AssetPreview>),
    Original(EngineeringOriginal),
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
    /// Catalog connection is closed only after all jobs are joined.
    database: DatabaseConnection,
    /// Actual runtime-bound observation port is installed once after southward ownership exists.
    capabilities: std::sync::OnceLock<Arc<dyn SouthwardCapabilities>>,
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
    jobs: Arc<Semaphore>,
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
    /// Immutable model cache; synchronous guards never cross an await.
    cache: StdMutex<Cache>,
    /// Serializes file-before-catalog publication and quota observations.
    publication: Mutex<()>,
    /// Keeps worker owners joinable even after a caller stops waiting.
    tasks: Mutex<JoinSet<()>>,
    /// Fences new work before shutdown cancellation.
    stopping: AtomicBool,
    /// All owned workers inherit cancellation from this root.
    stopped: CancellationToken,
}

impl EngineeringService {
    /// Assemble real availability before accepting HTTP imports; no driver is loaded.
    pub async fn new(
        settings: EngineeringSettings,
        database: DatabaseConnection,
        runtime: Handle,
        authentication: Arc<dyn AuthenticationAuthority>,
    ) -> NGResult<Arc<Self>> {
        settings.validate()?;
        let catalog = EngineeringAssetRepository::list(&database, settings.max_assets)
            .await
            .map_err(|error| EngineeringError::Storage(error.to_string()))?;
        let store_settings = settings.clone();
        // Startup has exactly one filesystem initializer; no unbounded blocking pool.
        let store = runtime
            .spawn_blocking(move || Assets::open(store_settings, &catalog))
            .await
            .map_err(|error| EngineeringError::Task(error.to_string()))?;
        let (assets, validator, unavailable_reason) = match store {
            Ok(store) => {
                let assets = Arc::new(store);
                let validator_settings = settings.clone();
                let directory = assets.directory().to_path_buf();
                let initialized = runtime
                    .spawn_blocking(move || SchemaValidator::new(validator_settings, &directory))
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
        let output_bytes = settings
            .max_input_bytes
            .checked_mul(settings.max_jobs)
            .ok_or(EngineeringError::Capacity("download byte budget overflow"))?;
        Ok(Arc::new_cyclic(|owner| Self {
            owner: owner.clone(),
            runtime,
            database,
            capabilities: std::sync::OnceLock::new(),
            authentication,
            jobs: Arc::new(Semaphore::new(settings.max_jobs)),
            models: Arc::new(Semaphore::new(settings.model_pool_bytes)),
            outputs: Arc::new(Semaphore::new(output_bytes)),
            page_outputs: Arc::new(Semaphore::new(
                settings.max_browse_bytes * settings.max_jobs,
            )),
            mapping_outputs: Arc::new(Semaphore::new(
                settings.max_mapping_bytes * settings.max_jobs,
            )),
            source_scratch: Arc::new(Semaphore::new(
                settings.max_source_bytes * settings.max_jobs,
            )),
            source_outputs: Arc::new(Semaphore::new(
                settings.max_source_bytes * settings.max_jobs,
            )),
            publication_snapshots: Arc::new(Semaphore::new(
                settings.max_mapping_bytes * settings.max_jobs,
            )),
            settings,
            assets,
            validator,
            unavailable_reason,
            cache: StdMutex::new(Cache::default()),
            publication: Mutex::new(()),
            tasks: Mutex::new(JoinSet::new()),
            stopping: AtomicBool::new(false),
            stopped: CancellationToken::new(),
        }))
    }

    /// Fence, cancel and join every job; a dropped shutdown waiter retains this owner.
    pub async fn shutdown(&self) -> NGResult<()> {
        self.stopping.store(true, Ordering::Release);
        self.stopped.cancel();
        let mut tasks = self.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            result.map_err(|error| EngineeringError::Task(error.to_string()))?;
        }
        self.cache
            .lock()
            .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?
            .entries
            .clear();
        Ok(())
    }

    pub(crate) fn bind_capabilities(
        &self,
        capabilities: Arc<dyn SouthwardCapabilities>,
    ) -> NGResult<()> {
        self.capabilities.set(capabilities).map_err(|_| {
            NGError::InvalidStateError("engineering observation port is already installed".into())
        })
    }

    async fn authorize_import(
        &self,
        principal: &AuthenticatedPrincipal,
    ) -> NGResult<ng_gateway_models::authentication::AuthorizationDecision> {
        let decision = self
            .authentication
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &Permission::Any(vec![
                    Permission::AnyRole(vec![
                        ng_gateway_models::constants::SYSTEM_ADMIN_ROLE_CODE.into()
                    ]),
                    Permission::Scope("engineering:write".into()),
                ]),
            )
            .await?;
        if !decision.allowed || decision.credential_generation != principal.credential_generation {
            return Err(ng_gateway_error::auth::AuthError::Forbidden.into());
        }
        Ok(decision)
    }

    /// Publication observers share offline job ownership and cannot detach compilation.
    pub(crate) async fn prepare_publication(
        &self,
        digest: AssetDigest,
        request: PublicationRequest,
        coordinator: Arc<ConfigurationCoordinator>,
    ) -> NGResult<PreparedPublication> {
        match self
            .submit(
                Work::Publication {
                    digest,
                    request: Box::new(request),
                    coordinator,
                },
                None,
            )
            .await?
        {
            Reply::Publication(proposal) => Ok(*proposal),
            _ => Err(NGError::InvalidStateError(
                "engineering publication reply kind mismatch".into(),
            )),
        }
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

    /// Submit into an owned task, then bound the caller's observation lifetime separately.
    async fn submit(&self, work: Work, requested_deadline: Option<Instant>) -> NGResult<Reply> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(EngineeringError::Stopping.into());
        }
        let permit = Arc::clone(&self.jobs)
            .try_acquire_owned()
            .map_err(|_| EngineeringError::Capacity("owned engineering jobs"))?;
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
            while let Some(result) = tasks.try_join_next() {
                result.map_err(|error| EngineeringError::Task(error.to_string()))?;
            }
            if self.stopping.load(Ordering::Acquire) {
                return Err(EngineeringError::Stopping.into());
            }
            let service = self.owner.upgrade().ok_or(EngineeringError::Stopping)?;
            let job_cancel = cancelled.clone();
            tasks.spawn_on(
                async move {
                    let result = service.run(work, permit, &job_cancel, deadline).await;
                    if send.send(result).is_err() {
                        debug!("engineering worker completed after its caller disconnected");
                    }
                },
                &self.runtime,
            );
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

    /// Execute one accepted job; all blocking tasks are awaited before releasing its slot.
    async fn run(
        &self,
        work: Work,
        permit: OwnedSemaphorePermit,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Reply> {
        self.check(cancelled, deadline)?;
        match work {
            Work::Compilation(job) => {
                let bytes = job.max_bytes();
                let work = job.max_work();
                let overhead =
                    std::mem::size_of::<ng_gateway_sdk::engineering::CompilationOutput>()
                        + 2 * std::mem::size_of::<usize>()
                        + std::mem::size_of::<OwnedSemaphorePermit>();
                let envelope = bytes
                    .checked_add(overhead)
                    .filter(|value| {
                        bytes > 0
                            && work > 0
                            && work <= self.settings.max_source_work
                            && *value <= self.settings.max_model_bytes
                    })
                    .ok_or(EngineeringError::Capacity(
                        "native source compilation envelope/work",
                    ))?;
                let reservation = self.reserve_model(envelope)?;
                let context = ng_gateway_sdk::engineering::CompileContext {
                    deadline: deadline.into_std(),
                    cancel: cancelled.clone(),
                    max_bytes: bytes,
                    max_work: work,
                };
                // Input graphs and construction bytes belong to the actual CPU task.
                // This surrounding engineering worker retains count through the join.
                let result = self
                    .runtime
                    .spawn_blocking(move || {
                        context.check()?;
                        let value = job.execute(context)?;
                        if value.retained_bytes == 0 || value.retained_bytes > bytes {
                            return Err(ng_gateway_sdk::error::DriverError::ResourceExhausted {
                                resource: "native source compiler returned an unadmitted value"
                                    .into(),
                            });
                        }
                        let retained_bytes = value.retained_bytes + overhead;
                        let mut reservation = reservation;
                        let retained = reservation.split(retained_bytes).ok_or_else(|| {
                            ng_gateway_sdk::error::DriverError::ExecutionError(
                                "native source result admission cannot be retained".into(),
                            )
                        })?;
                        Ok(Arc::new(
                            ng_gateway_sdk::engineering::CompilationOutput::new(
                                value.value,
                                retained_bytes,
                                Box::new(retained),
                            ),
                        ))
                    })
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))?;
                self.check(cancelled, deadline)?;
                drop(permit);
                Ok(Reply::Compilation(result))
            }
            Work::Document { bytes, principal } => {
                let limits = self.limits();
                let source = self
                    .runtime
                    .spawn_blocking(move || Source::document(Bytes::from(bytes), limits))
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                self.check(cancelled, deadline)?;
                let decision = timeout_at(deadline, self.authorize_import(&principal))
                    .await
                    .map_err(|_| EngineeringError::Deadline)??;
                let info = self
                    .persist(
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
                drop(permit);
                Ok(Reply::Import(info))
            }
            Work::Info { digest } => {
                let info = self.info(digest).await?;
                self.check(cancelled, deadline)?;
                drop(permit);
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
                let page = EngineeringPublicationRepository::current_contract(
                    &self.database,
                    channel_id,
                    self.settings.max_browse_bytes,
                )
                .await?;
                self.check(cancelled, deadline)?;
                drop(permit);
                Ok(Reply::Contract(Box::new(EngineeringOutput::new(
                    page,
                    Box::new(output),
                ))))
            }
            Work::Publication {
                digest,
                request,
                coordinator,
            } => {
                match &request.acquisition {
                    ng_gateway_models::domain::engineering_publication::PublicationAcquisition::Mms {mapping,contract}=>{
                        Mapper::validate(mapping,self.settings.max_mapping_points)?;
                        contract.validate()?;
                    }
                    ng_gateway_models::domain::engineering_publication::PublicationAcquisition::Goose {mapping}=>{
                        super::goose_mapping::validate(digest,mapping,&self.settings)?;
                    }
                }
                let snapshot_admission = Arc::clone(&self.publication_snapshots)
                    .try_acquire_many_owned(self.settings.max_mapping_bytes as u32)
                    .map_err(|_| {
                        EngineeringError::Capacity("engineering publication snapshot bytes")
                    })?;
                let output = PageReservation {
                    permit: Arc::clone(&self.mapping_outputs)
                        .try_acquire_many_owned(self.settings.max_mapping_bytes as u32)
                        .map_err(|_| {
                            EngineeringError::Capacity("retained engineering mapping bytes")
                        })?,
                };
                let info = self.info(digest).await?;
                for document in request
                    .acquisition
                    .contract()
                    .into_iter()
                    .flat_map(|contract| &contract.documents)
                {
                    let info = self.info(document.digest).await?;
                    self.verify_original(&info, cancelled, deadline).await?;
                }
                let model = self.load_model(&info, cancelled, deadline).await?;
                let mut goose_inputs = Vec::new();
                if let ng_gateway_models::domain::engineering_publication::PublicationAcquisition::Goose {mapping}=&request.acquisition {
                    if !matches!(info.source,AssetSource::Scl {..}) {return Err(EngineeringError::InvalidInput("GOOSE publication primary original must be SCL".into()).into());}
                    goose_inputs.try_reserve_exact(mapping.sources.len()).map_err(|_|EngineeringError::Capacity("GOOSE publication source references"))?;
                    for source in &mapping.sources {
                        self.check(cancelled,deadline)?;
                        let observation=self.info(source.selection.observation.digest).await?;
                        GoosePlanner::validate_sources(&info,&observation)?;
                        let graph=self.load_model(&observation,cancelled,deadline).await?;
                        let declarations=self.native_declarations(&observation,cancelled,deadline).await?;
                        goose_inputs.push(super::goose_mapping::SourceInput {observation:graph,declarations});
                    }
                }
                let transaction = self.database.begin().await?;
                let snapshot = match coordinator
                    .publication_snapshot(&transaction, &request, &self.settings)
                    .await
                {
                    Ok(snapshot) => {
                        transaction.commit().await?;
                        snapshot
                    }
                    Err(error) => {
                        transaction.rollback().await?;
                        return Err(error);
                    }
                };
                self.check(cancelled, deadline)?;
                let settings = self.settings.clone();
                let material_coordinator = Arc::clone(&coordinator);
                let compile_cancelled = cancelled.clone();
                let mut proposal = self
                    .runtime
                    .spawn_blocking(move || {
                        let mapping=match &request.acquisition {
                            ng_gateway_models::domain::engineering_publication::PublicationAcquisition::Mms {mapping,..}=>
                                ng_gateway_models::domain::engineering_publication::PublicationMapping::from(Mapper::new(model.model(),settings.max_mapping_points,settings.max_mapping_bytes).compile(digest,mapping)?),
                            ng_gateway_models::domain::engineering_publication::PublicationAcquisition::Goose {mapping}=>
                                ng_gateway_models::domain::engineering_publication::PublicationMapping::from(super::goose_mapping::compile(digest,mapping,model.model(),&goose_inputs,&settings,&mut ||{
                                    if compile_cancelled.is_cancelled() {Err(EngineeringError::Stopping)}
                                    else if Instant::now()>=deadline {Err(EngineeringError::Deadline)}else{Ok(())}
                                })?),
                        };
                        coordinator.prepare_publication(
                            *request,
                            EngineeringOutput::new(mapping, Box::new(output)),
                            snapshot,
                            settings,
                        )
                    })
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                self.check(cancelled, deadline)?;
                // The complete publication CPU job has joined. Native material preparation
                // may now call this same Originals owner; retaining this slot would reject
                // its own nested work when max_jobs is one. Snapshot/output reservations
                // and the admitted outer completion task remain owned throughout.
                drop(permit);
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
                let transaction = self.database.begin().await?;
                let declarations = EngineeringPublicationRepository::capture_declarations(
                    &transaction,
                    request.channel_id,
                    request.configuration_revision,
                    self.settings.max_browse_bytes,
                )
                .await?;
                transaction.commit().await?;
                self.verify_capture_documents(&declarations, cancelled, deadline)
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
                self.verify_capture_documents(&capture.declarations, cancelled, deadline)
                    .await?;
                let limits = self.limits();
                let metadata = capture.metadata;
                let original = capture.original;
                let source = self
                    .runtime
                    .spawn_blocking(move || Source::parse_mms(original, metadata, limits))
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                let (source, model) = self.compile(source, reservation).await?;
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
                let info = self.persist(source, cancelled, deadline, evidence).await?;
                drop(declarations_admission);
                self.cache_graph(&info, model)?;
                drop(permit);
                Ok(Reply::Import(info))
            }
            Work::Import { bytes, principal } => {
                let reservation = self.reserve_model(self.settings.max_model_bytes)?;
                let limits = self.limits();
                let source = self
                    .runtime
                    .spawn_blocking(move || Source::parse_scl(Bytes::from(bytes), limits))
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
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
                let (source, model) = self.compile(source, reservation).await?;
                self.check(cancelled, deadline)?;
                let decision = timeout_at(deadline, self.authorize_import(&principal))
                    .await
                    .map_err(|_| EngineeringError::Deadline)??;
                let info = self
                    .persist(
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
                drop(permit);
                Ok(Reply::Import(info))
            }
            Work::Nsd {
                role,
                bytes,
                principal,
            } => {
                let (source, model) = self
                    .namespace_source(Bytes::from(bytes), role, cancelled, deadline)
                    .await?;
                self.check(cancelled, deadline)?;
                let decision = timeout_at(deadline, self.authorize_import(&principal))
                    .await
                    .map_err(|_| EngineeringError::Deadline)??;
                let info = self
                    .persist(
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
                drop(permit);
                Ok(Reply::Import(info))
            }
            Work::Preview {
                digest,
                offset,
                limit,
            } => {
                if limit == 0 || limit > self.settings.max_preview_page {
                    return Err(EngineeringError::InvalidInput(
                        "preview page exceeds its item budget".into(),
                    )
                    .into());
                }
                let output = self.reserve_page()?;
                let info = self.info(digest).await?;
                let model = self.load_model(&info, cancelled, deadline).await?;
                self.check(cancelled, deadline)?;
                let page = Browser::new(
                    model.model(),
                    digest,
                    self.settings.max_preview_page,
                    self.settings.max_browse_bytes,
                )
                .preview(info, offset, limit)?;
                drop(permit);
                Ok(Reply::Preview(EngineeringOutput::new(
                    page,
                    Box::new(output),
                )))
            }
            Work::ModelSource {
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
                    ng_gateway_models::domain::engineering::AssetSource::Nsd { .. }
                ) {
                    self.load_namespace(&info, cancelled, deadline).await?
                } else {
                    self.load_model(&info, cancelled, deadline).await?
                };
                let declarations = self.native_declarations(&info, cancelled, deadline).await?;
                let provenance = source_provenance(info.source)?;
                drop(permit);
                Ok(Reply::ModelSource(
                    ng_gateway_sdk::engineering::ModelSource {
                        digest,
                        provenance,
                        graph,
                        declarations,
                    },
                ))
            }
            Work::Original { digest, max_bytes } => {
                let info = self.info(digest).await?;
                if info.size_bytes > max_bytes as u64 {
                    return Err(
                        EngineeringError::Capacity("requested original source bytes").into(),
                    );
                }
                let output = Arc::clone(&self.outputs)
                    .try_acquire_many_owned(
                        u32::try_from(info.size_bytes)
                            .map_err(|_| EngineeringError::Integrity("download length overflow"))?,
                    )
                    .map_err(|_| EngineeringError::Capacity("retained original download bytes"))?;
                let store = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
                let source = info.source.clone();
                let bytes = self
                    .runtime
                    .spawn_blocking(move || store.read(&info))
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                self.check(cancelled, deadline)?;
                drop(permit);
                Ok(Reply::Original(EngineeringOriginal {
                    source,
                    bytes: Bytes::from_owner(RetainedContent {
                        bytes: bytes.into_boxed_slice(),
                        permit: output,
                    }),
                }))
            }
            Work::Mapping { digest, request } => {
                Mapper::validate(&request, self.settings.max_mapping_points)?;
                let bytes = u32::try_from(self.settings.max_mapping_bytes)
                    .map_err(|_| EngineeringError::Capacity("mapping byte budget overflow"))?;
                let output = PageReservation {
                    permit: Arc::clone(&self.mapping_outputs)
                        .try_acquire_many_owned(bytes)
                        .map_err(|_| {
                            EngineeringError::Capacity("retained engineering mapping bytes")
                        })?,
                };
                let info = self.info(digest).await?;
                let model = self.load_model(&info, cancelled, deadline).await?;
                self.check(cancelled, deadline)?;
                let maximum_points = self.settings.max_mapping_points;
                let maximum_bytes = self.settings.max_mapping_bytes;
                let page = self
                    .runtime
                    .spawn_blocking(move || {
                        Mapper::new(model.model(), maximum_points, maximum_bytes)
                            .compile(digest, &request)
                    })
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                self.check(cancelled, deadline)?;
                drop(permit);
                Ok(Reply::Mapping(EngineeringOutput::new(
                    page,
                    Box::new(output),
                )))
            }
            Work::GooseSource(request) => {
                GoosePlanner::validate(&request)?;
                let bytes = u32::try_from(self.settings.max_source_bytes)
                    .map_err(|_| EngineeringError::Capacity("GOOSE source byte budget overflow"))?;
                let output = PageReservation {
                    permit: Arc::clone(&self.source_outputs)
                        .try_acquire_many_owned(bytes)
                        .map_err(|_| {
                            EngineeringError::Capacity("retained GOOSE source-plan bytes")
                        })?,
                };
                let scratch = Arc::clone(&self.source_scratch)
                    .try_acquire_many_owned(bytes)
                    .map_err(|_| EngineeringError::Capacity("GOOSE source construction bytes"))?;
                let declaration_info = self.info(request.declaration.digest).await?;
                let observation_info = self.info(request.observation.digest).await?;
                GoosePlanner::validate_sources(&declaration_info, &observation_info)?;
                let declaration = self
                    .load_model(&declaration_info, cancelled, deadline)
                    .await?;
                let observation = self
                    .load_model(&observation_info, cancelled, deadline)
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
                let captured_declarations = self
                    .runtime
                    .spawn_blocking(move || {
                        let original = capture_assets.read(&capture_info)?;
                        super::observed::captured_declarations(
                            &original,
                            &capture_info.source,
                            (bytes as usize).checked_sub(original.len()).ok_or(
                                EngineeringError::Capacity("GOOSE captured original bytes"),
                            )?,
                        )
                    })
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                self.verify_capture_documents(&captured_declarations, cancelled, deadline)
                    .await?;
                if let ng_gateway_models::domain::ied_contract::CapturedDeclarations::Published {
                    snapshot,
                } = &captured_declarations
                {
                    for claim in &snapshot.contract.substitution {
                        let original = self.info(claim.source).await?;
                        if !matches!(
                            original.source,
                            ng_gateway_models::domain::engineering::AssetSource::Document {}
                        ) {
                            return Err(EngineeringError::Integrity(
                                "PICS assertion source is not a supporting original",
                            )
                            .into());
                        }
                        self.verify_original(&original, cancelled, deadline).await?;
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
                    if !matches!(&info.source, ng_gateway_models::domain::engineering::AssetSource::Nsd { identity, .. } if identity.role() == role)
                    {
                        return Err(EngineeringError::Integrity(
                            "GOOSE namespace original has a different committed role",
                        )
                        .into());
                    }
                    let owner = self.load_namespace(&info, cancelled, deadline).await?;
                    namespace_owners.try_reserve(1).map_err(|_| {
                        EngineeringError::Capacity("retained namespace source references")
                    })?;
                    namespace_owners.push((info, owner));
                }
                self.check(cancelled, deadline)?;
                let settings = self.settings.clone();
                let source_cancelled = cancelled.clone();
                let page = self
                    .runtime
                    .spawn_blocking(move || {
                        let mut namespaces = Vec::new();
                        namespaces
                            .try_reserve_exact(namespace_owners.len())
                            .map_err(|_| {
                                EngineeringError::Capacity("namespace borrowed source references")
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
                        drop(scratch);
                        result
                    })
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                self.check(cancelled, deadline)?;
                drop(permit);
                Ok(Reply::GooseSource(Box::new(EngineeringOutput::new(
                    page,
                    Box::new(output),
                ))))
            }
            Work::Comparison(request) => {
                Comparer::validate(&request, self.settings.max_preview_page)?;
                let output = self.reserve_page()?;
                let declaration_info = self.info(request.declaration.digest).await?;
                let observation_info = self.info(request.observation.digest).await?;
                Comparer::validate_sources(&declaration_info, &observation_info)?;
                let declaration = self
                    .load_model(&declaration_info, cancelled, deadline)
                    .await?;
                let observation = self
                    .load_model(&observation_info, cancelled, deadline)
                    .await?;
                let declarations = self
                    .native_declarations(&observation_info, cancelled, deadline)
                    .await?;
                self.check(cancelled, deadline)?;
                let settings = self.settings.clone();
                // The retained host job owns both model reservations, its configured
                // comparison scratch bound and this bounded CPU worker until join.
                let comparison_cancelled = cancelled.clone();
                let page = self
                    .runtime
                    .spawn_blocking(move || {
                        Comparer::new(&settings).page(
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
                        )
                    })
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                self.check(cancelled, deadline)?;
                drop(permit);
                Ok(Reply::Comparison(Box::new(EngineeringOutput::new(
                    page,
                    Box::new(output),
                ))))
            }
            Work::Browse { digest, request } => {
                Browser::validate_request(&request, self.settings.max_preview_page)?;
                let output = self.reserve_page()?;
                let info = self.info(digest).await?;
                let model = self.load_model(&info, cancelled, deadline).await?;
                self.check(cancelled, deadline)?;
                let page = Browser::new(
                    model.model(),
                    digest,
                    self.settings.max_preview_page,
                    self.settings.max_browse_bytes,
                )
                .page(request)?;
                drop(permit);
                Ok(Reply::Browse(EngineeringOutput::new(
                    page,
                    Box::new(output),
                )))
            }
        }
    }

    /// Native preparation reads only the exact historical snapshot in the verified MMS original.
    /// Original+archive scratch and retained contract have independent shared host admissions.
    async fn native_declarations(
        &self,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<ng_gateway_sdk::engineering::DeclarationSource> {
        self.check(cancelled, deadline)?;
        let snapshot_digest = match &info.source {
            ng_gateway_models::domain::engineering::AssetSource::Mms {
                declarations: CapturedDeclarationProvenance::Published { snapshot_digest },
                ..
            } => *snapshot_digest,
            ng_gateway_models::domain::engineering::AssetSource::Mms {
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
        let mut retention = Arc::clone(&self.source_outputs)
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
        let claims =
            self.runtime
                .spawn_blocking(move || {
                    if parse_cancelled.is_cancelled() {
                        return Err(EngineeringError::Stopping.into());
                    }
                    if Instant::now() >= deadline {
                        return Err(EngineeringError::Deadline.into());
                    }
                    let original = assets.read(&metadata)?;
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
                })
                .await
                .map_err(|error| EngineeringError::Task(error.to_string()))??;
        self.check(cancelled, deadline)?;
        self.verify_capture_documents(&claims, cancelled, deadline)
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
                    + std::mem::size_of::<OwnedSemaphorePermit>()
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

    /// Admission stays attached to every returned page until its last encoded body owner.
    fn reserve_page(&self) -> Result<PageReservation, EngineeringError> {
        let bytes = u32::try_from(self.settings.max_browse_bytes)
            .map_err(|_| EngineeringError::Capacity("page byte budget overflow"))?;
        let permit = Arc::clone(&self.page_outputs)
            .try_acquire_many_owned(bytes)
            .map_err(|_| EngineeringError::Capacity("retained engineering page bytes"))?;
        Ok(PageReservation { permit })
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
        EngineeringAssetRepository::get(&self.database, digest)
            .await
            .map_err(|error| EngineeringError::Storage(error.to_string()))?
            .ok_or_else(|| EngineeringError::NotFound.into())
    }

    /// Reserve the exact model or native construction envelope after evicting cache references.
    /// References held by active readers and CPU jobs keep their original admission charged.
    fn reserve_model(&self, bytes: usize) -> Result<OwnedSemaphorePermit, EngineeringError> {
        let permits = u32::try_from(bytes)
            .ok()
            .filter(|_| bytes > 0 && bytes <= self.settings.max_model_bytes)
            .ok_or(EngineeringError::Capacity(
                "engineering model reservation envelope",
            ))?;
        loop {
            if let Ok(permit) = Arc::clone(&self.models).try_acquire_many_owned(permits) {
                return Ok(permit);
            }
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| EngineeringError::Task("engineering cache is poisoned".into()))?;
            let oldest = cache
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.tick)
                .map(|(id, _)| *id);
            let Some(oldest) = oldest else {
                return Err(EngineeringError::Capacity(
                    "retained engineering model bytes",
                ));
            };
            cache.entries.remove(&oldest);
        }
    }

    /// Compile only in a count/memory-admitted blocking lane and retain its join.
    async fn compile(
        &self,
        source: Source,
        permit: OwnedSemaphorePermit,
    ) -> NGResult<(Source, Arc<ng_gateway_sdk::engineering::Compiled<Model>>)> {
        let limits = self.limits();
        self.runtime
            .spawn_blocking(move || {
                let model = source.compile(limits)?;
                Ok((
                    source,
                    Arc::new(ng_gateway_sdk::engineering::Compiled::new(
                        model,
                        permit.num_permits(),
                        Box::new(permit),
                    )),
                ))
            })
            .await
            .map_err(|error| EngineeringError::Task(error.to_string()))?
    }

    /// The admitted engineering worker retains this streaming CPU/IO task through actual completion.
    /// Each chunk checks the original deadline/retirement outside cache or database locks.
    async fn verify_original(
        &self,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<()> {
        self.check(cancelled, deadline)?;
        let owner = self.owner.upgrade().ok_or(EngineeringError::Stopping)?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let checked = info.clone();
        let cancel = cancelled.clone();
        self.runtime
            .spawn_blocking(move || assets.verify(&checked, &mut || owner.check(&cancel, deadline)))
            .await
            .map_err(|error| EngineeringError::Task(error.to_string()))??;
        self.check(cancelled, deadline)?;
        Ok(())
    }

    /// Verify bounded immutable referenced bytes before/after network capture, outside SQL locks.
    async fn verify_capture_documents(
        &self,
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
            self.verify_original(&info, cancelled, deadline).await?;
        }
        Ok(())
    }

    /// Compare the exact captured documentary claims under the same short asset commit transaction.
    async fn guard_capture_declarations<C: ConnectionTrait>(
        &self,
        transaction: &C,
        source: &ng_gateway_models::domain::engineering::AssetSource,
    ) -> NGResult<()> {
        let ng_gateway_models::domain::engineering::AssetSource::Mms {
            channel_id,
            configuration_revision,
            declarations,
            ..
        } = source
        else {
            return Ok(());
        };
        let current = EngineeringPublicationRepository::capture_declarations(
            transaction,
            *channel_id,
            *configuration_revision,
            self.settings.max_browse_bytes,
        )
        .await?;
        if ng_gateway_sdk::engineering::CapturedDeclarationProvenance::try_from(
            capture::DeclarationFacts(&current),
        )? != *declarations
        {
            return Err(NGError::ConfigurationConflict(
                "captured documentary declarations changed before source commit".into(),
            ));
        }
        Ok(())
    }

    async fn persist(
        &self,
        source: Source,
        cancelled: &CancellationToken,
        deadline: Instant,
        evidence: SourceCommit<'_>,
    ) -> NGResult<AssetInfo> {
        let publication = self.publication.lock().await;
        let metadata = source.metadata();
        self.check(cancelled, deadline)?;
        if let Some(binding) = &evidence.binding {
            binding.check_runtime()?;
        }
        if let Some(info) = EngineeringAssetRepository::get(&self.database, source.digest)
            .await
            .map_err(|error| EngineeringError::Storage(error.to_string()))?
        {
            if info.size_bytes != source.original.len() as u64 || info.source != metadata {
                return Err(EngineeringError::Integrity(
                    "catalog metadata differs from validated original source",
                )
                .into());
            }
            self.verify_original(&info, cancelled, deadline).await?;
            let transaction = self.database.begin().await?;
            transaction
                .execute(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "UPDATE auth_policy_state SET revision=revision WHERE id=1",
                ))
                .await?;
            AuthIdentityRepository::guard_authorized_session(
                &transaction,
                evidence.principal,
                evidence.policy_revision,
            )
            .await?;
            if evidence.binding.is_some() {
                self.guard_capture_declarations(&transaction, &metadata)
                    .await?;
            }
            if let Some(binding) = &evidence.binding {
                binding.check_runtime()?;
            }
            self.check(cancelled, deadline)?;
            transaction.commit().await?;
            return Ok(info);
        }
        let (count, bytes) = EngineeringAssetRepository::usage(&self.database)
            .await
            .map_err(|error| EngineeringError::Storage(error.to_string()))?;
        if count >= self.settings.max_assets as u64
            || bytes
                .checked_add(source.original.len() as u64)
                .is_none_or(|bytes| bytes > self.settings.max_asset_bytes)
        {
            return Err(
                EngineeringError::Capacity("durable engineering source count/bytes").into(),
            );
        }
        let info = AssetInfo {
            digest: source.digest,
            size_bytes: source.original.len() as u64,
            source: metadata,
            imported_by: format!("user:{}", evidence.principal.user_id),
            created_at: Utc::now(),
        };
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        self.runtime
            .spawn_blocking(move || assets.publish(&source))
            .await
            .map_err(|error| EngineeringError::Task(error.to_string()))??;
        let transaction = self
            .database
            .begin()
            .await
            .map_err(|error| EngineeringError::Storage(error.to_string()))?;
        let result = async {
            self.check(cancelled, deadline)?;
            transaction
                .execute(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "UPDATE auth_policy_state SET revision=revision WHERE id=1",
                ))
                .await
                .map_err(|error| EngineeringError::Storage(error.to_string()))?;
            AuthIdentityRepository::guard_authorized_session(
                &transaction,
                evidence.principal,
                evidence.policy_revision,
            )
            .await?;
            if evidence.binding.is_some() {
                self.guard_capture_declarations(&transaction, &info.source)
                    .await?;
            }
            if let Some(binding) = &evidence.binding {
                binding.check_runtime()?;
            }
            let row = EngineeringAssetRepository::insert(&transaction, &info)
                .await
                .map_err(|error| EngineeringError::Storage(error.to_string()))?;
            self.check(cancelled, deadline)?;
            if let Some(binding) = &evidence.binding {
                binding.check_runtime()?;
            }
            Ok::<_, NGError>(row)
        }
        .await;
        match result {
            Ok(info) => {
                transaction
                    .commit()
                    .await
                    .map_err(|error| EngineeringError::Storage(error.to_string()))?;
                drop(publication);
                Ok(info)
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .map_err(|error| EngineeringError::Storage(error.to_string()))?;
                let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
                let digest = info.digest;
                self.runtime
                    .spawn_blocking(move || assets.remove_orphan(digest))
                    .await
                    .map_err(|error| EngineeringError::Task(error.to_string()))??;
                Err(error)
            }
        }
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
        while cache.entries.len() > self.settings.max_cached_models {
            let oldest = cache
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.tick)
                .map(|(digest, _)| *digest);
            if let Some(oldest) = oldest {
                cache.entries.remove(&oldest);
            }
        }
        Ok(())
    }

    /// Reload only digest-verified bytes; online connections never participate in this path.
    async fn load_model(
        &self,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Arc<ng_gateway_sdk::engineering::Compiled<Model>>> {
        self.check(cancelled, deadline)?;
        info.source.validate()?;
        if matches!(
            info.source,
            ng_gateway_models::domain::engineering::AssetSource::Document {}
                | ng_gateway_models::domain::engineering::AssetSource::Nsd { .. }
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
            self.verify_original(info, cancelled, deadline).await?;
            return graph
                .downcast_arc::<ng_gateway_sdk::engineering::Compiled<Model>>()
                .map_err(|_| {
                    EngineeringError::Integrity("cached source is not a server model").into()
                });
        }
        let permit = self.reserve_model(self.settings.max_model_bytes)?;
        let assets = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
        let info_copy = info.clone();
        let limits = self.limits();
        let source = self
            .runtime
            .spawn_blocking(move || {
                Source::reload(
                    Bytes::from(assets.read(&info_copy)?),
                    &info_copy.source,
                    limits,
                )
            })
            .await
            .map_err(|error| EngineeringError::Task(error.to_string()))??;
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
        let (_, model) = self.compile(source, permit).await?;
        self.check(cancelled, deadline)?;
        self.cache_graph(info, Arc::clone(&model))?;
        Ok(model)
    }

    /// One retained host path validates NSD schema and complete semantics under shared admission.
    async fn namespace_source(
        &self,
        original: Bytes,
        role: ng_gateway_sdk::engineering::NsdRole,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<(
        Source,
        Arc<ng_gateway_sdk::engineering::Compiled<ng_proto_iec61850::nsd::Document>>,
    )> {
        self.check(cancelled, deadline)?;
        let mut reservation = self.reserve_model(self.settings.max_model_bytes)?;
        let limits = ng_proto_iec61850::nsd::Limits {
            max_input_bytes: self.settings.max_input_bytes,
            max_bytes: self.settings.max_model_bytes,
            max_work: self.settings.max_source_work,
            ..ng_proto_iec61850::nsd::Limits::default()
        };
        let parse_cancelled = cancelled.clone();
        let result = self
            .runtime
            .spawn_blocking(move || {
                Source::parse_nsd(original, role, limits, &mut || {
                    if parse_cancelled.is_cancelled() || Instant::now() >= deadline {
                        Err(ng_proto_iec61850::nsd::Error::Cancelled)
                    } else {
                        Ok(())
                    }
                })
            })
            .await
            .map_err(|error| EngineeringError::Task(error.to_string()))?;
        self.check(cancelled, deadline)?;
        let (source, namespace) = result?;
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
                    + std::mem::size_of::<OwnedSemaphorePermit>(),
            )
            .ok_or(EngineeringError::Capacity("complete NSD graph owner"))?;
        if reserved_bytes > reservation.num_permits() {
            return Err(EngineeringError::Capacity("complete retained NSD graph").into());
        }
        let excess = reservation.num_permits() - reserved_bytes;
        drop(
            reservation
                .split(excess)
                .ok_or(EngineeringError::Integrity(
                    "NSD graph admission cannot be trimmed",
                ))?,
        );
        Ok((
            source,
            Arc::new(ng_gateway_sdk::engineering::Compiled::new(
                namespace,
                reserved_bytes,
                Box::new(reservation),
            )),
        ))
    }

    /// Restart/native reads reverify originals and source metadata before exposing a typed graph.
    async fn load_namespace(
        &self,
        info: &AssetInfo,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Arc<ng_gateway_sdk::engineering::Compiled<ng_proto_iec61850::nsd::Document>>>
    {
        self.check(cancelled, deadline)?;
        if !matches!(
            info.source,
            ng_gateway_models::domain::engineering::AssetSource::Nsd { .. }
        ) {
            return Err(EngineeringError::Integrity("namespace source role is absent").into());
        }
        info.source.validate()?;
        let role = match &info.source {
            ng_gateway_models::domain::engineering::AssetSource::Nsd { identity, .. } => {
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
            self.verify_original(info, cancelled, deadline).await?;
            graph.downcast_arc::<ng_gateway_sdk::engineering::Compiled<ng_proto_iec61850::nsd::Document>>()
                .map_err(|_| EngineeringError::Integrity("cached source is not an NSD namespace"))?
        } else {
            let store = Arc::clone(self.assets.as_ref().ok_or_else(|| self.unavailable())?);
            let checked = info.clone();
            let bytes = self
                .runtime
                .spawn_blocking(move || store.read(&checked))
                .await
                .map_err(|error| EngineeringError::Task(error.to_string()))??;
            self.check(cancelled, deadline)?;
            self.namespace_source(Bytes::from(bytes), role, cancelled, deadline)
                .await?
                .1
        };
        let matches = match &info.source {
            ng_gateway_models::domain::engineering::AssetSource::Nsd {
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
    async fn capture_mms(
        &self,
        request: CaptureRequest,
        principal: AuthenticatedPrincipal,
        deadline: std::time::Instant,
    ) -> NGResult<AssetInfo> {
        let capabilities = Arc::clone(self.capabilities.get().ok_or(NGError::ServiceUnavailable)?);
        tokio::time::timeout_at(deadline.into(), self.authorize_import(&principal))
            .await
            .map_err(|_| EngineeringError::Deadline)??;
        match self
            .submit(
                Work::Capture {
                    request,
                    principal,
                    capabilities,
                },
                Some(deadline.into()),
            )
            .await?
        {
            Reply::Import(info) => Ok(info),
            _ => Err(NGError::InvalidStateError(
                "captured engineering reply kind mismatch".into(),
            )),
        }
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
        request: MappingRequest,
    ) -> NGResult<EngineeringOutput<MappingPreview>> {
        match self.submit(Work::Mapping { digest, request }, None).await? {
            Reply::Mapping(page) => Ok(page),
            _ => Err(NGError::InvalidStateError(
                "engineering reply kind mismatch".into(),
            )),
        }
    }
    async fn original(&self, digest: AssetDigest) -> NGResult<EngineeringOriginal> {
        match self
            .submit(
                Work::Original {
                    digest,
                    max_bytes: self.settings.max_input_bytes,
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
        request: BrowseRequest,
    ) -> NGResult<EngineeringOutput<BrowsePage>> {
        match self.submit(Work::Browse { digest, request }, None).await? {
            Reply::Browse(page) => Ok(page),
            _ => Err(NGError::InvalidStateError(
                "engineering reply kind mismatch".into(),
            )),
        }
    }
    async fn compare(
        &self,
        request: ComparisonRequest,
    ) -> NGResult<EngineeringOutput<ComparisonPage>> {
        match self.submit(Work::Comparison(request), None).await? {
            Reply::Comparison(page) => Ok(*page),
            _ => Err(NGError::InvalidStateError(
                "engineering comparison reply kind mismatch".into(),
            )),
        }
    }
    async fn plan_goose_source(
        &self,
        request: SourceRequest,
    ) -> NGResult<EngineeringOutput<SourcePlan>> {
        match self.submit(Work::GooseSource(request), None).await? {
            Reply::GooseSource(page) => Ok(*page),
            _ => Err(NGError::InvalidStateError(
                "GOOSE source-plan reply kind mismatch".into(),
            )),
        }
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
            Ok(ng_gateway_sdk::engineering::Original { digest, provenance, bytes: original.bytes })
        }, self.runtime.clone()).await
    }
    async fn model(
        &self,
        digest: AssetDigest,
        context: ng_gateway_sdk::engineering::ReadContext,
    ) -> ng_gateway_sdk::error::DriverResult<ng_gateway_sdk::engineering::ModelSource> {
        TokioContext::new(async {
            if context.cancel.is_cancelled() { return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable); }
            let reply = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(ng_gateway_sdk::error::DriverError::ServiceUnavailable),
                reply = self.submit(Work::ModelSource { digest, max_bytes: context.max_bytes, max_model_bytes: context.max_model_bytes }, Some(context.deadline.into())) => reply.map_err(source_read_error)?,
            };
            match reply {
                Reply::ModelSource(source) => Ok(source),
                _ => Err(ng_gateway_sdk::error::DriverError::ExecutionError("compiled source reply kind mismatch".into())),
            }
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
    source: ng_gateway_models::domain::engineering::AssetSource,
) -> NGResult<ng_gateway_sdk::engineering::Provenance> {
    source.validate()?;
    Ok(match source {
        ng_gateway_models::domain::engineering::AssetSource::Document {} => {
            ng_gateway_sdk::engineering::Provenance::Document
        }
        ng_gateway_models::domain::engineering::AssetSource::Scl { profile, .. } => {
            ng_gateway_sdk::engineering::Provenance::Scl { profile }
        }
        ng_gateway_models::domain::engineering::AssetSource::Nsd {
            schema, identity, ..
        } => ng_gateway_sdk::engineering::Provenance::Nsd { schema, identity },
        ng_gateway_models::domain::engineering::AssetSource::Mms {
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
#[path = "goose_service_tests.rs"]
mod goose_source_tests;

#[cfg(test)]
#[path = "native_compilation_tests.rs"]
mod native_compilation_tests;

#[cfg(test)]
#[path = "nsd_service_tests.rs"]
mod nsd_service_tests;

#[cfg(test)]
mod commit_tests {
    use super::{EngineeringService, Source, SourceCommit};
    use async_trait::async_trait;
    use bytes::Bytes;
    use ng_gateway_error::{NGError, NGResult};
    use ng_gateway_models::{
        authentication::{AuthenticationAuthority, AuthorizationDecision, Permission},
        domain::capability::{CapabilityBinding, CapabilityInvocation},
        settings::EngineeringSettings,
    };
    use ng_gateway_repository::engineering_asset::EngineeringAssetRepository;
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
                auth.db.clone(),
                Handle::current(),
                std::sync::Arc::clone(&auth.service) as std::sync::Arc<dyn AuthenticationAuthority>,
            )
            .await?;
            let decision = auth
                .service
                .authorize(
                    principal.user_id,
                    principal.credential_generation,
                    &Permission::AnyRole(vec![
                        ng_gateway_models::constants::SYSTEM_ADMIN_ROLE_CODE.into(),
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
                "../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd"
            );
            let source = Source::parse_scl(Bytes::copy_from_slice(bytes), Limits::default())?;
            let digest = source.digest;
            let result = service
                .persist(
                    source,
                    &CancellationToken::new(),
                    Instant::now() + Duration::from_secs(2),
                    SourceCommit {
                        binding: Some(&binding),
                        principal: &principal,
                        policy_revision: decision.policy_revision,
                    },
                )
                .await;
            assert!(if logout {
                matches!(result, Err(NGError::Authentication(_)))
            } else {
                matches!(result, Err(NGError::ConfigurationConflict(_)))
            });
            assert_eq!(EngineeringAssetRepository::usage(&auth.db).await?, (0, 0));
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
                        auth.db.clone(),
                        Handle::current(),
                        std::sync::Arc::clone(&auth.service)
                            as std::sync::Arc<dyn AuthenticationAuthority>,
                    )
                    .await?;
                    let source = if document {
                        Source::document(
                            Bytes::from_static(b"opaque laboratory material"),
                            Limits::default(),
                        )?
                    } else {
                        Source::parse_scl(Bytes::from_static(include_bytes!("../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd")), Limits::default())?
                    };
                    let digest = source.digest;
                    let decision = service.authorize_import(&principal).await?;
                    if duplicate {
                        service.persist(if document { Source::document(Bytes::from_static(b"opaque laboratory material"), Limits::default())? } else { Source::parse_scl(Bytes::from_static(include_bytes!("../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd")), Limits::default())? }, &CancellationToken::new(), Instant::now()+Duration::from_secs(3), SourceCommit { binding: None, principal: &principal, policy_revision: decision.policy_revision }).await?;
                    }
                    if logout {
                        auth.service.logout(&principal).await?;
                    } else {
                        auth.db
                            .execute(sea_orm::Statement::from_string(
                                sea_orm::DatabaseBackend::Sqlite,
                                "UPDATE auth_policy_state SET revision=revision+1 WHERE id=1",
                            ))
                            .await?;
                    }
                    let result = service
                        .persist(
                            source,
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
                    assert_eq!(
                        EngineeringAssetRepository::usage(&auth.db).await?.0,
                        u64::from(duplicate)
                    );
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
