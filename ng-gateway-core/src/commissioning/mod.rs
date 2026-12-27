//! Commissioning drafts share the production authority but never publish samples themselves.

mod capture;
mod iec61850;
mod mailbox;
mod mms;
mod options;
mod project;
mod publication;
mod readback;
mod source;
mod target;
mod task;
pub(crate) mod verification;
mod workbook;

use self::{project::Original, source::Acquisition, task::Registry};
use crate::{
    configuration::ConfigurationCoordinator, engineering::service::EngineeringService,
    southward::NGSouthwardManager,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::{AuthenticationAuthority, Permission, SessionProof},
    domain::commissioning::{
        comparison,
        iec61850::{Worksheet, WorksheetOrigin},
        invalid,
        limits::{Assessed, CommissioningSettings, OriginalLimits},
        publication::{AuthorizedReceipt, ChangeId, Confirmation, Preview},
        task::{Operation, Options, Progress, Start},
        verification::{Inspection, Page, Query, Readback, Recheck},
        Authority, CandidatePage, Draft, DraftVersion, Edit, NewDraft, PageRequest,
    },
    domain::configuration::{edit, ConfigurationChange},
    domain::control::access::{Access, Address, SetAccess},
    domain::engineering_publication::{PublicationPreview, PublicationRequest},
    error::{auth::AuthError, engineering::EngineeringError, NGError, NGResult},
    lifecycle::StartupContext,
    ports::{
        capability::Capabilities,
        commissioning::{Commissioning, CommissioningStore, DraftDetail, Operator, Revision},
        configuration_write::EditPhase,
        engineering::EngineeringOutput,
    },
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::EngineeringSettings,
    web::input::RequestInput,
};
use ng_gateway_runtime::{admission::ByteBudget, cpu::CpuPool, execution::ProcessMemory};
use ng_gateway_sdk::engineering::AssetDigest;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, Semaphore},
};
use uuid::Uuid;

/// All access is mediated by the host. Only admitted acquisition jobs can add live facts.
pub(crate) struct CommissioningService {
    registry: Mutex<Registry>,
    coordinator: Arc<ConfigurationCoordinator>,
    boot: Uuid,
    southward: Arc<NGSouthwardManager>,
    store: Arc<dyn CommissioningStore>,
    authentication: Arc<dyn AuthenticationAuthority>,
    capabilities: Arc<dyn Capabilities>,
    engineering: Arc<EngineeringService>,
    limits: CommissioningSettings,
    browse_count: usize,
    browse_bytes: usize,
    input_bytes: usize,
    original_limits: OriginalLimits,
    timeout: Duration,
    jobs: Arc<Semaphore>,
    budget: ByteBudget,
    cpu: Arc<CpuPool>,
}

/// Dependencies and deployment policy supplied by the original gateway owner.
pub(crate) struct CommissioningContext<'a> {
    /// Sole topology publisher and activation supervisor.
    pub coordinator: Arc<ConfigurationCoordinator>,
    /// Original running southward owner, including its verified registrations.
    pub southward: Arc<NGSouthwardManager>,
    /// Host runtime for bounded job supervision.
    pub runtime: Handle,
    /// Authorization against the same immutable policy graph as the rest of the gateway.
    pub authentication: Arc<dyn AuthenticationAuthority>,
    /// The host owns native readback authorization and lifecycle fences.
    pub capabilities: Arc<dyn Capabilities>,
    /// Engineering service owning original IEC files and model compilation.
    pub engineering: Arc<EngineeringService>,
    /// Explicitly configured limits and isolated routes.
    pub settings: &'a CommissioningSettings,
    /// Original input and response bounds.
    pub engineering_settings: &'a EngineeringSettings,
    /// Process-owned allocation domain.
    pub original: &'a ProcessMemory,
    /// Bounded CPU executor, shared with the original process owner.
    pub cpu: Arc<CpuPool>,
}

/// Fixed permissions. Unknown operations are not representable.
#[derive(Clone, Copy)]
enum Right {
    Read,
    Edit,
    Publish,
    Change,
    Maintain(edit::Operation),
    Controls,
    Access,
    Verify,
    Observe,
    Isolated,
}

impl CommissioningService {
    /// This constructor opens no device sessions, readers or periodic discovery tasks.
    pub(crate) fn new(context: CommissioningContext<'_>) -> NGResult<Self> {
        let limits = context.settings.clone();
        limits.validate()?;
        let jobs = Arc::new(Semaphore::new(limits.max_tasks));
        let budget = context.original.category(limits.max_task_bytes)?;
        let verification = verification::Owner::new(
            Arc::clone(&context.coordinator.commissioning),
            context.runtime.clone(),
            context.original,
            &limits,
        )?;
        context
            .coordinator
            .verification
            .set(verification)
            .map_err(|_| {
                NGError::InvalidStateError("verification owner already installed".into())
            })?;
        Ok(Self {
            registry: Mutex::new(Registry::new(context.runtime, &budget, limits.max_tasks)?),
            southward: context.southward,
            boot: Uuid::new_v4(),
            store: Arc::clone(&context.coordinator.commissioning),
            coordinator: context.coordinator,
            authentication: context.authentication,
            capabilities: context.capabilities,
            engineering: context.engineering,
            original_limits: OriginalLimits {
                files: context.engineering_settings.max_assets as u64,
                bytes: context.engineering_settings.max_asset_bytes,
            },
            limits,
            browse_count: context.engineering_settings.max_preview_page,
            browse_bytes: context.engineering_settings.max_browse_bytes,
            input_bytes: context.engineering_settings.max_input_bytes,
            timeout: Duration::from_millis(context.engineering_settings.request_timeout_ms),
            jobs,
            budget,
            cpu: context.cpu,
        })
    }

    /// Reclaim uncommitted source fragments before enabling any new work.
    pub(crate) async fn recover(&self, startup: &StartupContext) -> NGResult<()> {
        loop {
            startup.check()?;
            if !self.store.reclaim(true).await? {
                return Ok(());
            }
        }
    }

    /// Yield between writer commands. The durable watermark makes a timeout,
    /// a disconnected observer, or a restart safe at every completed page.
    async fn release_pages(&self, access: Authority) {
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until
            && access
                .deadline
                .is_none_or(|deadline| Instant::now() < deadline)
        {
            match self.store.reclaim(false).await {
                Ok(true) => tokio::task::yield_now().await,
                Ok(false) => break,
                Err(error) => {
                    tracing::warn!(%error,"Deferred commissioning retirement");
                    break;
                }
            }
        }
    }

    /// Scope authorization precedes every data read, and actual session validity
    /// is independently rechecked under the repository's transaction.
    async fn access(&self, operator: &Operator, right: Right) -> NGResult<Authority> {
        let deadline = operator
            .received_at
            .checked_add(self.timeout)
            .ok_or(EngineeringError::Deadline)?;
        if Instant::now() >= deadline {
            return Err(EngineeringError::Deadline.into());
        }
        let principal = &operator.principal;
        let mut alternatives = vec![Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.to_owned()])];
        match right {
            Right::Read => {
                alternatives.push(Permission::Scope("engineering:read".into()));
                alternatives.push(Permission::Scope("engineering:write".into()));
                alternatives.push(Permission::Scope("engineering:publish".into()));
            }
            Right::Edit => alternatives.push(Permission::Scope("engineering:write".into())),
            Right::Change => alternatives.push(edit::Operation::change_entry()),
            Right::Maintain(operation) => alternatives.push(operation.permission()),
            Right::Publish => alternatives.push(Permission::Scope("engineering:publish".into())),
            Right::Verify => alternatives.push(Permission::All(vec![
                Permission::Scope("engineering:publish".into()),
                Permission::Scope("engineering:verify".into()),
            ])),
            Right::Access => alternatives.push(Permission::Scope("control:engineer".into())),
            Right::Controls => alternatives.push(Permission::All(vec![
                Permission::Scope("engineering:publish".into()),
                Permission::Scope("control:engineer".into()),
            ])),
            Right::Observe | Right::Isolated => alternatives.push(Permission::All(vec![
                Permission::Scope("engineering:write".into()),
                Permission::Scope(
                    if matches!(right, Right::Observe) {
                        "engineering:observe"
                    } else {
                        "engineering:isolated"
                    }
                    .into(),
                ),
            ])),
        }
        let grant = self
            .authentication
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &Permission::Any(alternatives),
            )
            .await?;
        if !grant.allowed
            || grant.credential_generation != principal.credential_generation
            || principal.bootstrap_required
        {
            return Err(AuthError::Forbidden.into());
        }
        Ok(Authority {
            session: SessionProof::try_from(principal)?,
            policy_revision: grant.policy_revision,
            deadline: Some(deadline),
        })
    }

    /// Confirm that the referenced scope has not moved while input was being supplied.
    async fn editable(&self, access: Authority, v: DraftVersion) -> NGResult<Draft> {
        let draft = self.store.draft(access, v.draft_id).await?;
        if draft.version != v || draft.change_id.is_some() {
            return Err(NGError::ConfigurationConflict(
                "this draft was changed or already published".into(),
            ));
        }
        Ok(draft)
    }
}

#[async_trait]
impl Commissioning for CommissioningService {
    async fn discard(&self, actor: Operator, review: edit::Discard) -> NGResult<()> {
        let access = self.access(&actor, Right::Change).await?;
        let claim = self.registry.lock().await.claim(review.draft_id.get())?;
        self.store.discard_edit(access, review, claim).await
    }

    async fn propose(
        &self,
        actor: Operator,
        basis: edit::Basis,
        command: RequestInput<ConfigurationChange>,
    ) -> RequestInput<NGResult<Assessed<edit::Review>>> {
        let context = command.context();
        command
            .then(|change| async move {
                let authority = self
                    .access(&actor, Right::Maintain((&change).into()))
                    .await?;
                self.authorize_edit(&actor, authority, &change).await?;
                basis.validate(&change)?;
                let _permit = self
                    .jobs
                    .try_acquire()
                    .map_err(|_| EngineeringError::Capacity("commissioning tasks"))?;
                self.release_pages(authority).await;
                self.coordinator
                    .stage_edit(
                        change,
                        EditPhase::Propose {
                            authority,
                            basis,
                            limits: (&self.limits).into(),
                            budget: self.budget.clone(),
                        },
                        &context,
                    )
                    .await
            })
            .await
    }

    async fn options(&self, actor: Operator) -> NGResult<Options> {
        let access = self.access(&actor, Right::Read).await?;
        let _lease = self.authentication.session_lease(&actor.principal).await?;
        let edit = self.permitted(&actor, access, Right::Edit).await?;
        let publish = self.permitted(&actor, access, Right::Publish).await?;
        let controls = self.permitted(&actor, access, Right::Controls).await?;
        let verify = self.permitted(&actor, access, Right::Verify).await?;
        let observe = edit && self.permitted(&actor, access, Right::Observe).await?;
        let isolated = edit && self.permitted(&actor, access, Right::Isolated).await?;
        let drivers = self.southward.commissioning_drivers()?;
        let mut targets = Vec::new();
        if isolated {
            for target in &self.limits.isolated_targets {
                if target::interface(&target.interface, target.source_ip).is_ok() {
                    targets.push((target.protocol, target.endpoint, target.mms_tls.is_some()));
                }
            }
        }
        let capacity = self.store.capacity(access, self.original_limits).await?;
        Ok(Options {
            capacity,
            edit,
            publish,
            controls,
            verify,
            observe,
            isolated,
            task_seconds: self.limits.max_task_secs,
            max_candidates: self.limits.max_candidates,
            page: self.browse_count,
            max_input_bytes: self.input_bytes,
            drivers,
            targets,
        })
    }
    async fn worksheet(
        &self,
        actor: Operator,
        version: DraftVersion,
        origin: WorksheetOrigin,
    ) -> NGResult<EngineeringOutput<Worksheet>> {
        let access = self.access(&actor, Right::Edit).await?;
        let stored = self
            .store
            .engineering(access, version, origin, &self.budget)
            .await?
            .ok_or(EngineeringError::NotFound("IEC 61850 worksheet"))?;
        let page = self
            .engineering
            .open_worksheet(stored, access.deadline.ok_or(EngineeringError::Deadline)?)
            .await?;
        let current = self.access(&actor, Right::Edit).await?;
        if current.session != access.session || current.policy_revision != access.policy_revision {
            return Err(AuthError::Forbidden.into());
        }
        Ok(page)
    }
    async fn stage_iec61850(
        &self,
        actor: Operator,
        version: DraftVersion,
        digest: AssetDigest,
        input: RequestInput<PublicationRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<PublicationPreview>>> {
        let grant = async {
            let access = self.access(&actor, Right::Edit).await?;
            let guard = self.registry.lock().await.claim(version.draft_id)?;
            let draft = self.editable(access, version).await?;
            input.check_target(&draft)?;
            let permit = Arc::clone(&self.jobs)
                .try_acquire_owned()
                .map_err(|_| EngineeringError::Capacity("commissioning tasks"))?;
            Ok::<_, NGError>((access, draft, guard, permit))
        }
        .await;
        let (access, draft, _guard, _permit) = match grant {
            Ok(scope) => scope,
            Err(cause) => return input.map(|_| Err(cause)),
        };
        let checked = self
            .engineering
            .prepare_publication(digest, input, Arc::clone(&self.coordinator))
            .await;
        checked
            .then(|proposal| async move {
                let proposal = proposal?;
                self.coordinator
                    .stage_project(access, draft, &proposal, &self.budget)
                    .await?;
                Ok(proposal.preview())
            })
            .await
    }
    async fn inspect(&self, actor: Operator, request: Readback) -> NGResult<Inspection> {
        self.inspect_destination(actor, request).await
    }
    async fn recheck(
        &self,
        actor: Operator,
        request: Recheck,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::verification::RunId> {
        let access = self.access(&actor, Right::Publish).await?;
        self.coordinator.recheck(access, request).await
    }
    async fn verification(&self, actor: Operator, query: Query) -> NGResult<Page> {
        let access = self.access(&actor, Right::Publish).await?;
        self.store
            .verification(access, query, self.browse_bytes)
            .await
    }
    async fn control_access(&self, actor: Operator, address: Address) -> NGResult<Access> {
        self.store
            .control_access(self.access(&actor, Right::Access).await?, address)
            .await
    }
    async fn update_access(
        &self,
        actor: Operator,
        request: RequestInput<SetAccess>,
    ) -> RequestInput<NGResult<Access>> {
        let address = request.address;
        let access = match self.access(&actor, Right::Access).await {
            Ok(access) => access,
            Err(error) => return request.map(|_| Err(error)),
        };
        self.coordinator
            .set_access(Arc::clone(&self.store), access, request)
            .await
            .then(|result| async move {
                result?;
                self.store.control_access(access, address).await
            })
            .await
    }

    async fn start(
        self: Arc<Self>,
        actor: Operator,
        version: DraftVersion,
        request: Start,
    ) -> NGResult<Progress> {
        self.launch(actor, version, request).await
    }

    async fn task(&self, actor: Operator, id: Uuid) -> NGResult<Progress> {
        let access = self.access(&actor, Right::Read).await?;
        self.registry.lock().await.progress(access, id)
    }

    async fn command(
        &self,
        actor: Operator,
        id: Uuid,
        version: DraftVersion,
        command: Operation,
    ) -> NGResult<Progress> {
        let access = self.access(&actor, Right::Isolated).await?;
        self.registry
            .lock()
            .await
            .send(access, id, version, command, &self.budget)
    }

    async fn stop(&self, actor: Operator, id: Uuid) -> NGResult<Progress> {
        let access = self.access(&actor, Right::Edit).await?;
        self.registry.lock().await.stop(access, id)
    }

    async fn open(&self, actor: Operator, input: NewDraft) -> NGResult<DraftVersion> {
        let access = self.access(&actor, Right::Edit).await?;
        self.release_pages(access).await;
        if input.restore.is_some() {
            let right = self.access(&actor, Right::Publish).await?;
            if right.policy_revision != access.policy_revision {
                return Err(NGError::ServiceUnavailable);
            }
        }
        self.store.create(access, input).await
    }

    async fn directory(
        &self,
        actor: Operator,
        list: ng_gateway_domain::domain::commissioning::List,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::DraftPage> {
        self.store
            .drafts(self.access(&actor, Right::Read).await?, list)
            .await
    }

    async fn detail(&self, actor: Operator, id: Uuid) -> NGResult<DraftDetail> {
        let access = self.access(&actor, Right::Read).await?;
        let draft = self.store.draft(access, id).await?;
        let sources = self.store.sources(access, draft.version).await?;
        let task_id = self.registry.lock().await.active(access, id);
        let (observable, isolated_endpoint) =
            if draft.target.restoration.is_none() && draft.change_id.is_none() && task_id.is_none()
            {
                self.availability(&actor, access, &draft).await?
            } else {
                (false, None)
            };
        Ok(DraftDetail {
            draft,
            sources,
            task_id,
            observable,
            isolated_endpoint,
        })
    }

    async fn revise(
        &self,
        actor: Operator,
        version: DraftVersion,
        edit: Revision,
    ) -> NGResult<DraftVersion> {
        let access = self.access(&actor, Right::Edit).await?;
        let draft = self.editable(access, version).await?;
        let _exclusive = self.registry.lock().await.claim(version.draft_id)?;
        if draft.target.restoration.is_some() && !matches!(edit, Revision::Close) {
            return Err(invalid(
                "a historical proposal can only be reviewed, confirmed or discarded",
            ));
        }
        let next = match edit {
            Revision::ClearMapping => Edit::ClearMapping,
            Revision::Target(target) => {
                if draft.engineering.is_some() && target.channel != draft.target.channel {
                    return Err(invalid("revise the connection together with the IEC mapping or explicitly detach the mapping"));
                }
                Edit::Target(target)
            }
            Revision::Select(change) => Edit::Select(change),
            Revision::Resolve(choice) => Edit::Resolve(choice),
            Revision::Close => {
                let retired = self.store.edit(access, version, Edit::Close).await?;
                // The close is already durable. A later bounded cleanup cannot roll it back.
                while access
                    .deadline
                    .is_some_and(|deadline| Instant::now() < deadline)
                {
                    match self.store.reclaim(false).await {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(error) => {
                            tracing::warn!(%error,"Deferred commissioning source cleanup");
                            break;
                        }
                    }
                }
                return Ok(retired);
            }
            source => {
                self.release_pages(access).await;
                let permit = Arc::clone(&self.jobs)
                    .try_acquire_owned()
                    .map_err(|_| EngineeringError::Capacity("commissioning tasks"))?;
                let (acquisition, _permit, _lease) = match source {
                    Revision::Manual { label, entries } => {
                        let lease = self
                            .budget
                            .reserve(self.input_bytes)
                            .ok_or(EngineeringError::Capacity("commissioning manual input"))?;
                        (
                            Acquisition::manual(draft.protocol, label, entries)?,
                            permit,
                            lease,
                        )
                    }
                    Revision::Project { label, original } => {
                        return self
                            .import_project(
                                access,
                                actor.principal,
                                &draft,
                                label,
                                Original::Project(original),
                                permit,
                            )
                            .await;
                    }
                    Revision::Workbook { label, table } => {
                        return self
                            .import_project(
                                access,
                                actor.principal,
                                &draft,
                                label,
                                Original::Workbook(table),
                                permit,
                            )
                            .await;
                    }
                    Revision::Asset { label, digest } => {
                        let lease = self
                            .budget
                            .reserve(self.input_bytes)
                            .ok_or(EngineeringError::Capacity("commissioning asset input"))?;
                        (self.asset(&draft, label, digest).await?, permit, lease)
                    }
                    _ => {
                        return Err(NGError::InvalidStateError(
                            "invalid commissioning source".into(),
                        ))
                    }
                };
                return self.attach(access, version, acquisition).await;
            }
        };
        self.store.edit(access, version, next).await
    }

    async fn versions(
        &self,
        actor: Operator,
        query: ng_gateway_domain::domain::commissioning::history::Query,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::history::Page> {
        self.store
            .versions(self.access(&actor, Right::Publish).await?, query)
            .await
    }

    async fn inventory(
        &self,
        actor: Operator,
        request: ng_gateway_domain::domain::commissioning::inventory::Request,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::inventory::Summary> {
        let access = self.access(&actor, Right::Edit).await?;
        let _permit = Arc::clone(&self.jobs)
            .try_acquire_owned()
            .map_err(|_| EngineeringError::Capacity("commissioning tasks"))?;
        self.editable(access, request.version).await?;
        self.store
            .inventory(access, request, self.budget.clone())
            .await
    }

    async fn browse(&self, actor: Operator, mut request: PageRequest) -> NGResult<CandidatePage> {
        let access = self.access(&actor, Right::Read).await?;
        request.count = request.count.min(self.browse_count);
        request.bytes = self.browse_bytes;
        self.store.entries(access, request).await
    }

    async fn comparison(
        &self,
        actor: Operator,
        query: comparison::Query,
    ) -> NGResult<comparison::Page> {
        let access = self.access(&actor, Right::Publish).await?;
        self.store.comparison(access, query).await
    }

    async fn review(&self, actor: Operator, version: DraftVersion) -> NGResult<Assessed<Preview>> {
        let access = self.access(&actor, Right::Publish).await?;
        let _guard = self.registry.lock().await.claim(version.draft_id)?;
        let _permit = Arc::clone(&self.jobs)
            .try_acquire_owned()
            .map_err(|_| EngineeringError::Capacity("commissioning tasks"))?;
        let (context, candidate) = self.build_review(access, version).await?;
        if candidate.preview.impact.control_targets > 0 {
            self.access(&actor, Right::Controls).await?;
        }
        let history_bytes = candidate.history_bytes;
        let preview = self.coordinator.review(context, candidate).await?;
        self.store
            .stage_review(access, preview, history_bytes)
            .await
    }

    async fn publish(
        &self,
        actor: Operator,
        request: RequestInput<Confirmation>,
    ) -> RequestInput<NGResult<AuthorizedReceipt>> {
        let original = request.context();
        request
            .then(|confirmation| self.confirm(actor, original, confirmation))
            .await
    }

    async fn result(&self, actor: Operator, id: ChangeId) -> NGResult<AuthorizedReceipt> {
        let access = self.access(&actor, Right::Change).await?;
        let receipt = self
            .store
            .receipt(access, id)
            .await?
            .ok_or(EngineeringError::NotFound("configuration change"))?;
        self.authorize_result(&actor, access, receipt).await
    }
}
