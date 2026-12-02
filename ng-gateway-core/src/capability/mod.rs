//! Host-owned registered observation dispatch, admission and exact runtime fences.

#[cfg(all(test, target_os = "macos"))]
#[path = "../../tests/unit/capability/cold_allocation.rs"]
pub(crate) mod cold_allocation_tests;
#[cfg(test)]
#[path = "../../tests/unit/capability/native_response.rs"]
pub(crate) mod native_response;
mod preview;
mod quota;

use crate::{
    northward::{actor::AppActor, manager::NGNorthwardManager},
    southward::{native_driver::RuntimeDriver, NGSouthwardManager},
};
use async_trait::async_trait;
use maitake_sync::{blocking::Mutex as CreditMutex, spin::Spinlock};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    domain::{
        capability::{
            CapabilityDefinition, CapabilityInventory, CapabilityResourcePermission,
            CapabilityTarget,
        },
        resource_quota::{capability_admission::CapabilityAdmissionQuotaSnapshot, QuotaAmount},
    },
    error::{auth::AuthError, NGError, NGResult},
    ports::capability::{
        Capabilities, CapabilityBinding, CapabilityInvocation, CapabilityPublication,
        CapabilityResult, Observation, ObservationPublication,
    },
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::CapabilitySettings,
};
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_native::{budget::HostBudgetProvider, capability_manifest::CapabilityManifest};
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingWork, WorkOwner},
        future::AdmittedFuture,
        task::TaskSet,
        ByteBudget,
    },
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    admission::{ByteBudget as SdkBudget, ByteLease},
    cancellation::{Authority, Cancellation},
    capability::{Context, Definition, ResponseReservation},
    error::DriverError,
    southward::opcua_client::CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
    supervision::state::Phase,
};
use quota::{Refusal, Telemetry};
use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Captured immutable factory/driver pair belongs to the installed runtime.
struct Target {
    revision: u64,
    native: NativeTarget,
    definitions: InstalledDefinitions,
    ready: bool,
    boot_certificate: Option<Shared<Buffer<u8>>>,
}

type BorrowedDefinition<'a> = Definition<&'a str, &'a [BinaryOsType]>;

#[derive(Clone)]
pub(crate) enum InstalledDefinitions {
    Native(Arc<CapabilityManifest>),
    #[cfg(test)]
    Linked(&'static [Definition]),
}

impl InstalledDefinitions {
    fn iter(&self) -> impl Iterator<Item = BorrowedDefinition<'_>> {
        let (linked, native): (&[Definition], Option<&Arc<CapabilityManifest>>) = match self {
            Self::Native(manifest) => (&[][..], Some(manifest)),
            #[cfg(test)]
            Self::Linked(definitions) => (*definitions, None),
        };
        linked
            .iter()
            .map(Definition::borrowed)
            .chain(native.into_iter().flat_map(|manifest| manifest.iter()))
    }
}

impl Target {
    fn definition(&self, index: usize) -> NGResult<BorrowedDefinition<'_>> {
        self.definitions
            .iter()
            .nth(index)
            .ok_or_else(|| invalid("installed capability index is absent"))
    }
}
/// Retain the exact installed executable instance through native observation.
enum NativeTarget {
    Channel(RuntimeDriver),
    App(Arc<AppActor>),
}
impl Clone for NativeTarget {
    fn clone(&self) -> Self {
        match self {
            Self::Channel(driver) => Self::Channel(driver.clone()),
            Self::App(actor) => Self::App(Arc::clone(actor)),
        }
    }
}
impl NativeTarget {
    async fn invoke(
        &self,
        id: &str,
        request: bytes::Bytes,
        context: Context,
    ) -> NGResult<ng_gateway_sdk::capability::Reply> {
        match self {
            Self::Channel(driver) => driver
                .invoke_capability(id, request, context)
                .await
                .map_err(driver_error),
            Self::App(actor) => actor
                .invoke_capability(id, request, context)
                .await
                .map_err(northward_error),
        }
    }
    async fn retired(&self) {
        match self {
            Self::Channel(_) => std::future::pending::<()>().await,
            Self::App(actor) => actor.control_cancellation().cancelled().await,
        }
    }
}

struct Reservation {
    _count: OwnedSemaphorePermit,
    bytes: CreditMutex<ByteLease, Spinlock>,
    budget: SdkBudget,
    request_bytes: usize,
    response_limit: usize,
    telemetry: Arc<Telemetry>,
}
impl ResponseReservation for Reservation {
    fn allocation_budget(&self) -> &SdkBudget {
        &self.budget
    }
    fn response_limit(&self) -> usize {
        self.response_limit
    }
    fn reserve_response(
        &self,
        bytes: usize,
    ) -> Result<ByteLease, ng_gateway_error::capability::CapabilityError> {
        let exhausted = || ng_gateway_error::capability::CapabilityError::ResourceExhausted {
            resource: "original capability response backing",
        };
        if bytes > self.response_limit {
            self.telemetry.refuse(Refusal::Response);
            return Err(exhausted());
        }
        // Only bounded receipt arithmetic runs while the inline lock is held.
        // Allocation, callbacks, I/O and awaiting remain outside this section.
        {
            let mut original = self.bytes.lock();
            if original
                .bytes()
                .checked_sub(self.request_bytes)
                .is_some_and(|available| available >= bytes)
            {
                return original.split(bytes).ok_or_else(exhausted);
            }
        }
        self.budget
            .reserve(bytes)
            .inspect(|_| {
                self.telemetry.observe_backing(self.budget.used_bytes());
            })
            .ok_or_else(|| {
                self.telemetry.refuse(Refusal::Backing);
                exhausted()
            })
    }
}

/// Every operation is count/byte admitted and remains joined after its caller leaves.
pub(crate) struct CapabilityOwner {
    owner: Weak<Self>,
    runtime: Handle,
    manager: Arc<NGSouthwardManager>,
    northward: Arc<NGNorthwardManager>,
    authentication: Arc<dyn AuthenticationAuthority>,
    settings: CapabilitySettings,
    preview_timeout: Duration,
    preview_permission: Permission,
    count: Arc<Semaphore>,
    bytes: ByteBudget,
    sdk_bytes: SdkBudget,
    telemetry: Arc<Telemetry>,
    tasks: Mutex<TaskSet<()>>,
    stopping: AtomicBool,
    stopped: Authority,
    #[cfg(test)]
    authority_bytes: usize,
    failures: StdMutex<Vec<String>>,
}

/// One accepted native callback uses the already admitted publication's operation slot.
trait NativePublication: ObservationPublication {
    /// Intrinsic in-flight state prevents concurrent callbacks from amplifying one count grant.
    fn native_active(&self) -> &AtomicBool;
}

/// Native execution owns its original publication until completion or refused registration.
struct NativePermit<P: NativePublication>(Option<Arc<P>>);
impl<P: NativePublication> NativePermit<P> {
    /// Claim this publication's single native execution stage without another quota pool.
    fn new(publication: Arc<P>) -> NGResult<Self> {
        publication
            .native_active()
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| capacity("publication native work is already active"))?;
        Ok(Self(Some(publication)))
    }

    /// Borrow captured authority before the existing host accepts actual work.
    fn publication(&self) -> NGResult<&Arc<P>> {
        self.0.as_ref().ok_or(NGError::ServiceUnavailable)
    }

    /// Release execution eligibility after the real native join; retain authority through delivery.
    fn complete(mut self) -> Option<Arc<dyn ObservationPublication>> {
        let publication = self.0.take()?;
        publication.native_active().store(false, Ordering::Release);
        Some(publication)
    }
}
impl<P: NativePublication> Drop for NativePermit<P> {
    fn drop(&mut self) {
        if let Some(publication) = self.0.as_ref() {
            publication.native_active().store(false, Ordering::Release);
        }
    }
}
impl CapabilityOwner {
    pub(crate) fn new(
        runtime: Handle,
        manager: Arc<NGSouthwardManager>,
        northward: Arc<NGNorthwardManager>,
        authentication: Arc<dyn AuthenticationAuthority>,
        settings: CapabilitySettings,
        preview_timeout: Duration,
    ) -> NGResult<Arc<Self>> {
        settings.validate()?;
        if preview_timeout.is_zero() {
            return Err(invalid("certificate preview deadline must be positive"));
        }
        let bytes = ByteBudget::try_new(settings.max_pending_bytes)?;
        // At most one observation and one intrinsic native stage can coexist
        // per original operation. Completed slots are reaped before admission.
        let task_slots = settings
            .max_pending
            .checked_mul(2)
            .ok_or_else(|| invalid("capability task registry capacity overflow"))?;
        let tasks = TaskSet::new(&bytes, task_slots)
            .map_err(|_| capacity("capability task registry storage"))?;
        #[cfg(test)]
        let before_authority = bytes.used_bytes();
        let sdk_bytes = HostBudgetProvider::retained_sdk(&bytes)?;
        let stopped =
            Authority::new(sdk_bytes.clone()).map_err(|_| capacity("capability stop authority"))?;
        #[cfg(test)]
        let authority_bytes = bytes.used_bytes() - before_authority;
        Ok(Arc::new_cyclic(move |owner| Self {
            owner: owner.clone(),
            runtime,
            manager,
            northward,
            authentication,
            count: Arc::new(Semaphore::new(settings.max_pending)),
            bytes,
            sdk_bytes,
            telemetry: Arc::new(Telemetry::new()),
            settings,
            preview_timeout,
            preview_permission:
                ng_gateway_domain::domain::capability::preview::CertificatePreviewContract.into(),
            tasks: Mutex::new(tasks),
            stopping: AtomicBool::new(false),
            stopped,
            #[cfg(test)]
            authority_bytes,
            failures: StdMutex::new(Vec::new()),
        }))
    }
    fn target(&self, resource: CapabilityTarget) -> NGResult<Arc<Target>> {
        let target = match resource {
            CapabilityTarget::Channel(id) => {
                let channel = self
                    .manager
                    .runtime
                    .index
                    .channels
                    .get(&id)
                    .ok_or_else(|| invalid("channel has no installed runtime"))?;
                let boot_certificate = match &channel.boot_certificate {
                    Some(certificate)
                        if channel
                            .ingress
                            .shutdown_confirmed()
                            .map_err(|error| NGError::InvalidStateError(error.to_string()))? =>
                    {
                        Some(certificate.clone())
                    }
                    _ => None,
                };
                Target {
                    revision: channel.configuration_revision,
                    native: NativeTarget::Channel(channel.driver.clone()),
                    definitions: channel.definitions.clone(),
                    ready: channel.state.phase == Phase::Connected,
                    boot_certificate,
                }
            }
            CapabilityTarget::App(id) => {
                let actor = self
                    .northward
                    .get_app(id)
                    .ok_or_else(|| invalid("app has no installed runtime"))?;
                Target {
                    revision: actor.configuration_revision(),
                    definitions: actor.capabilities(),
                    ready: actor.get_connection_state().phase == Phase::Connected,
                    native: NativeTarget::App(actor),
                    boot_certificate: None,
                }
            }
        };
        if target.definitions.iter().count() > 16 {
            return Err(invalid("capability registration count exceeds policy"));
        }
        let mut names = BTreeSet::new();
        for definition in target.definitions.iter() {
            definition.validate().map_err(NGError::from)?;
            if !names.insert(definition.id) {
                return Err(invalid("capability identifier is registered twice"));
            }
        }
        Ok(Arc::new(target))
    }

    /// Read the configured driver's boot certificate before starting its transport.
    /// The copied public data can outlive a failed connection and its joined driver stop.
    pub(crate) async fn capture_boot_certificate(
        &self,
        channel_id: i32,
        revision: u64,
    ) -> NGResult<()> {
        let resource = CapabilityTarget::Channel(channel_id);
        let target = self.target(resource)?;
        let Some(definition) = target
            .definitions
            .iter()
            .find(|entry| entry.id == CAPABILITY_PUBLIC_CERTIFICATE_BOOT && !entry.requires_ready)
        else {
            return Ok(());
        };
        if target.revision != revision {
            return Err(NGError::ConfigurationConflict(
                "channel certificate revision changed".into(),
            ));
        }
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(definition.timeout_ms))
            .ok_or_else(|| invalid("certificate observation deadline overflow"))?;
        let reservation =
            self.reserve(definition.max_request_bytes, definition.max_response_bytes)?;
        let context = Context::new(deadline, self.stopped.clone(), reservation)?;
        let reply = context
            .observe(target.native.invoke(
                definition.id,
                bytes::Bytes::from_static(b"null"),
                context.clone(),
            ))
            .await?;
        let payload = reply.as_ref();
        let saved = Buffer::try_new(&self.bytes, payload.len(), |index| payload[index])?;
        let saved = Shared::try_new(&self.bytes, || saved)?;
        let NativeTarget::Channel(driver) = &target.native else {
            return Err(invalid("certificate observation did not select a channel"));
        };
        let mut channel = self
            .manager
            .runtime
            .index
            .channels
            .get_mut(&channel_id)
            .filter(|channel| {
                channel.configuration_revision == revision && channel.driver.same_instance(driver)
            })
            .ok_or_else(|| {
                NGError::ConfigurationConflict("channel certificate owner changed".into())
            })?;
        channel.boot_certificate = Some(saved);
        Ok(())
    }
    fn fence(&self, resource: CapabilityTarget, target: &Target) -> NGResult<()> {
        let current = match (resource, &target.native) {
            (CapabilityTarget::Channel(id), NativeTarget::Channel(driver)) => self
                .manager
                .runtime
                .index
                .channels
                .get(&id)
                .is_some_and(|entry| {
                    entry.configuration_revision == target.revision
                        && entry.driver.same_instance(driver)
                }),
            (CapabilityTarget::App(id), NativeTarget::App(actor)) => {
                self.northward.get_app(id).is_some_and(|entry| {
                    entry.configuration_revision() == target.revision
                        && Arc::ptr_eq(&entry, actor)
                        && !actor.control_cancellation().is_cancelled()
                })
            }
            _ => false,
        };
        if current {
            Ok(())
        } else {
            Err(NGError::ConfigurationConflict(
                "installed capability runtime changed".into(),
            ))
        }
    }
    fn permission(definition: &BorrowedDefinition<'_>) -> Permission {
        #[cfg(all(test, target_os = "macos"))]
        let _phase = cold_allocation_tests::phase("Core.permission");
        let mut alternatives = vec![
            Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
            Permission::Scope(definition.permission_scope.into()),
        ];
        if let Some(resource) = definition.resource_permission {
            alternatives.push(Permission::Resource {
                resource: resource.resource.into(),
                operation: resource.operation.into(),
            });
        }
        Permission::Any(alternatives)
    }
    async fn allowed(
        &self,
        principal: &AuthenticatedPrincipal,
        definition: &BorrowedDefinition<'_>,
    ) -> NGResult<bool> {
        Ok(self
            .authentication
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &Self::permission(definition),
            )
            .await?
            .allowed)
    }
    async fn before_deadline<T>(
        &self,
        deadline: Instant,
        work: impl std::future::Future<Output = NGResult<T>>,
    ) -> NGResult<T> {
        tokio::select! { biased;
            _ = self.stopped.cancelled() => Err(NGError::ServiceUnavailable),
            _ = tokio::time::sleep_until(deadline.into()) => Err(NGError::Timeout(Duration::ZERO)),
            result = work => result,
        }
    }
    fn reserve(
        &self,
        request_bytes: usize,
        response_bytes: usize,
    ) -> NGResult<Arc<dyn ResponseReservation>> {
        #[cfg(all(test, target_os = "macos"))]
        let _phase = cold_allocation_tests::phase("Core.reserve");
        if let Ok(mut tasks) = self.tasks.try_lock() {
            self.reap_completed(&mut tasks);
        }
        if self.stopping.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        let bytes = request_bytes
            .checked_add(response_bytes)
            .filter(|size| *size <= self.settings.max_pending_bytes)
            .ok_or_else(|| {
                self.telemetry.refuse(Refusal::Envelope);
                capacity("host observation request/response bytes")
            })?;
        let count = Arc::clone(&self.count).try_acquire_owned().map_err(|_| {
            self.telemetry.refuse(Refusal::Slots);
            capacity("host observation operations")
        })?;
        self.telemetry
            .observe_slots(self.settings.max_pending - self.count.available_permits());
        let bytes = self.sdk_bytes.reserve(bytes).ok_or_else(|| {
            self.telemetry.refuse(Refusal::Backing);
            capacity("capability retained bytes")
        })?;
        self.telemetry.observe_backing(self.bytes.used_bytes());
        Ok(Arc::new(Reservation {
            _count: count,
            bytes: CreditMutex::new_with_raw_mutex(bytes, Spinlock::new()),
            budget: self.sdk_bytes.clone(),
            request_bytes,
            response_limit: response_bytes,
            telemetry: Arc::clone(&self.telemetry),
        }))
    }
    fn record_failure(&self, reason: String) {
        let mut failures = match self.failures.lock() {
            Ok(failures) => failures,
            Err(poisoned) => {
                self.stopping.store(true, Ordering::Release);
                self.stopped.cancel();
                tracing::error!("capability failure accounting poisoned; stopping admission");
                poisoned.into_inner()
            }
        };
        if failures.len() < self.settings.max_pending {
            failures.push(reason);
        }
    }
    /// Reap completed infrastructure without retaining operation publications in cached outputs.
    fn reap_completed(&self, tasks: &mut TaskSet<()>) {
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                self.record_failure(error.to_string());
            }
        }
    }
    /// Register the actual native task in the same owner that joins admitted observations.
    fn spawn_blocking<P: NativePublication>(
        self: &Arc<Self>,
        publication: Arc<P>,
        work: BlockingWork,
    ) -> NGResult<AdmittedFuture<'static, NGResult<()>>> {
        publication.check()?;
        let budget = publication.host_budget().clone();
        if !work.is_admitted_by(&budget) || !budget.is_same_domain(&self.bytes) {
            return Err(invalid("native work belongs to another admission domain"));
        }
        let permit = NativePermit::new(publication)?;
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        let work = WorkOwner::new(job, permit);
        let owner = Arc::clone(self);
        AdmittedFuture::new(&budget, move || async move {
            let mut tasks = owner.tasks.lock().await;
            work.retained().publication()?.check()?;
            owner.reap_completed(&mut tasks);
            if owner.stopping.load(Ordering::Acquire) {
                return Err(NGError::ServiceUnavailable);
            }
            let native_publication = Arc::clone(work.retained().publication()?);
            let task_owner = Arc::clone(&owner);
            tasks
                .try_spawn_on(&owner.runtime, move || async move {
                    let native = PreparedBlockingTask::new(&task_owner.runtime, move || work.run())
                        .try_spawn();
                    match native {
                        Ok(native) => match native.await {
                            Ok(permit) => {
                                let publication = permit.complete();
                                completed.finish();
                                drop(native_publication);
                                drop(publication);
                            }
                            Err(error) => {
                                task_owner.record_failure(error.to_string());
                                completed.reject(std::io::Error::other(error.to_string()));
                                drop(native_publication);
                            }
                        },
                        Err((error, refused)) => {
                            drop(refused);
                            // No callback survives a refused task. Release the
                            // intrinsic stage before waking its original receiver.
                            completed.reject(error);
                            drop(native_publication);
                        }
                    }
                })
                .map_err(|_| capacity("supervised native work task storage"))?;
            Ok(())
        })
        .ok_or_else(|| capacity("native work registration future"))
    }

    pub(crate) fn quota_snapshot(&self) -> CapabilityAdmissionQuotaSnapshot {
        let observations = self.settings.max_pending - self.count.available_permits();
        CapabilityAdmissionQuotaSnapshot {
            owner_id: self.telemetry.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: chrono::Utc::now(),
            accepting: !self.stopping.load(Ordering::Acquire) && !self.stopped.is_cancelled(),
            observations: self
                .telemetry
                .slots(observations, self.settings.max_pending),
            backing: self
                .telemetry
                .backing(self.bytes.used_bytes(), self.bytes.limit()),
            refused_envelope: self.telemetry.refused(Refusal::Envelope),
            refused_slots: self.telemetry.refused(Refusal::Slots),
            refused_backing: self.telemetry.refused(Refusal::Backing),
            refused_response: self.telemetry.refused(Refusal::Response),
        }
    }

    /// Inspect the actual original admission counters across lifecycle boundaries.
    #[cfg(test)]
    pub(crate) fn admission_state(&self) -> (usize, usize) {
        (self.count.available_permits(), self.bytes.used_bytes())
    }

    /// The stop signal and its original SDK budget account are retained after task shutdown.
    #[cfg(test)]
    pub(crate) fn observed_authority_bytes(&self) -> usize {
        self.authority_bytes
    }

    /// Borrow the actual domain for the disposable physical-allocation observer.
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn observed_allocation_budget(&self) -> &ByteBudget {
        &self.bytes
    }

    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.stopping.store(true, Ordering::Release);
        self.stopped.cancel();
        let mut tasks = self.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                self.record_failure(error.to_string());
            }
        }
        tasks.close().map_err(|error| {
            NGError::ShutdownError(format!(
                "capability task registry retirement failed: {error}"
            ))
        })?;
        let failures = self
            .failures
            .lock()
            .map_err(|_| NGError::ShutdownError("capability failure accounting poisoned".into()))?;
        if !failures.is_empty() {
            return Err(NGError::ShutdownError(format!(
                "capability owners failed: {}",
                failures.join("; ")
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl Capabilities for CapabilityOwner {
    async fn admit_certificate_preview(
        &self,
        observation: Observation,
    ) -> NGResult<Arc<dyn ObservationPublication>> {
        preview::Publication::admit(
            self.owner.upgrade().ok_or(NGError::ServiceUnavailable)?,
            observation,
        )
        .await
    }
    async fn inventory(
        &self,
        resource: CapabilityTarget,
        observation: Observation,
    ) -> NGResult<CapabilityResult> {
        let principal = observation.principal;
        let deadline = observation
            .received_at
            .checked_add(Duration::from_secs(5))
            .ok_or_else(|| invalid("capability ingress deadline overflow"))?;
        let reservation = self.reserve(0, self.settings.max_pending_bytes.min(2 * 1024 * 1024))?;
        let session = self
            .before_deadline(deadline, async {
                self.authentication
                    .session_lease(&principal)
                    .await
                    .map_err(NGError::from)
            })
            .await?;
        let target = self.target(resource)?;
        let mut definitions = Vec::new();
        let mut selected = Vec::new();
        for (index, definition) in target.definitions.iter().enumerate() {
            if definition.platforms.iter().any(|platform| {
                std::mem::discriminant(platform) == std::mem::discriminant(&BinaryOsType::current())
            }) && self
                .before_deadline(deadline, self.allowed(&principal, &definition))
                .await?
            {
                selected.push(index);
                definitions.push(CapabilityDefinition {
                    id: definition.id.into(),
                    permission_scope: definition.permission_scope.into(),
                    resource_permission: definition.resource_permission.map(|permission| {
                        CapabilityResourcePermission {
                            resource: permission.resource.into(),
                            operation: permission.operation.into(),
                        }
                    }),
                    platforms: definition
                        .platforms
                        .iter()
                        .copied()
                        .map(ng_gateway_domain::enums::common::OsType::from)
                        .collect(),
                    request_schema: serde_json::from_str(definition.request_schema)?,
                    response_schema: serde_json::from_str(definition.response_schema)?,
                    max_request_bytes: definition.max_request_bytes,
                    max_response_bytes: definition.max_response_bytes,
                    timeout_ms: definition.timeout_ms,
                    requires_ready: definition.requires_ready,
                });
            }
        }
        if session.cancellation.is_cancelled() {
            return Err(AuthError::InvalidSession.into());
        }
        self.fence(resource, &target)?;
        let context = Context::new(deadline, session.cancellation.clone(), reservation)?;
        let response = context
            .respond(&CapabilityInventory {
                configuration_revision: target.revision.to_string(),
                definitions,
            })
            .map_err(NGError::from)?;
        let publication = Arc::new(Publication {
            binding: BoundCapabilities {
                owner: self.owner.upgrade().ok_or(NGError::ServiceUnavailable)?,
                target,
                resource,
                definitions: selected,
                principal,
                session,
                deadline,
                cancelled: Cancellation::from(self.stopped.clone())
                    .request()
                    .map_err(|_| capacity("capability binding cancellation"))?,
            },
            context,
            verified_revision: AtomicI64::new(-1),
            policy: self.authentication.policy_events(),
            native_active: AtomicBool::new(false),
        });
        publication.verify().await?;
        CapabilityResult::new(response, publication)
    }
    async fn bind(
        &self,
        resource: CapabilityTarget,
        capability_ids: Vec<String>,
        expected_revision: ng_gateway_domain::domain::configuration::ConfigurationRevision,
        principal: AuthenticatedPrincipal,
        deadline: Instant,
        cancelled: CancellationToken,
    ) -> NGResult<Box<dyn CapabilityBinding>> {
        if capability_ids.is_empty()
            || capability_ids.len() > 16
            || capability_ids.iter().any(|id| id.len() > 255)
        {
            return Err(invalid(
                "captured capability set exceeds registration policy",
            ));
        }
        let target = self.target(resource)?;
        if target.revision != u64::from(expected_revision) {
            return Err(NGError::ConfigurationConflict(
                "captured capability revision changed".into(),
            ));
        }
        let mut definitions = Vec::new();
        let mut names = BTreeSet::new();
        for id in capability_ids {
            if !names.insert(id.clone()) {
                return Err(invalid("captured capability is repeated"));
            }
            let (index, definition) = target
                .definitions
                .iter()
                .enumerate()
                .find(|(_, definition)| definition.id == id)
                .ok_or_else(|| invalid("captured capability is not registered"))?;
            if !definition.platforms.iter().any(|platform| {
                std::mem::discriminant(platform) == std::mem::discriminant(&BinaryOsType::current())
            }) {
                return Err(invalid(
                    "captured capability is not supported on this platform",
                ));
            }
            definitions.push(index);
        }
        let session = self
            .before_deadline(deadline, async {
                self.authentication
                    .session_lease(&principal)
                    .await
                    .map_err(NGError::from)
            })
            .await?;
        let binding = BoundCapabilities {
            owner: self.owner.upgrade().ok_or(NGError::ServiceUnavailable)?,
            target,
            resource,
            definitions,
            principal,
            session,
            deadline,
            cancelled: Cancellation::scope(Some(cancelled.into()), self.sdk_bytes.clone())
                .map_err(|_| capacity("capability binding cancellation"))?,
        };
        binding.verify().await?;
        Ok(Box::new(binding))
    }
    async fn admit(
        &self,
        resource: CapabilityTarget,
        capability_id: String,
        expected_revision: ng_gateway_domain::domain::configuration::ConfigurationRevision,
        observation: Observation,
    ) -> NGResult<Box<dyn CapabilityInvocation>> {
        let target = self.target(resource)?;
        if target.revision != u64::from(expected_revision) {
            return Err(NGError::ConfigurationConflict(
                "capability inventory revision changed".into(),
            ));
        }
        let definition = target
            .definitions
            .iter()
            .find(|entry| entry.id == capability_id)
            .ok_or_else(|| invalid("capability is not registered"))?;
        let deadline = observation
            .received_at
            .checked_add(Duration::from_millis(definition.timeout_ms))
            .ok_or_else(|| invalid("capability ingress deadline overflow"))?;
        self.prepare(
            resource,
            target,
            capability_id,
            observation.principal,
            Some(deadline),
            self.stopped.clone().into(),
        )
        .await
    }
}

impl CapabilityOwner {
    async fn prepare(
        &self,
        resource: CapabilityTarget,
        target: Arc<Target>,
        capability_id: String,
        principal: AuthenticatedPrincipal,
        deadline: Option<Instant>,
        cancelled: Cancellation,
    ) -> NGResult<Box<dyn CapabilityInvocation>> {
        let started = Instant::now();
        self.fence(resource, &target)?;
        let (definition_index, definition) = target
            .definitions
            .iter()
            .enumerate()
            .find(|(_, definition)| definition.id == capability_id)
            .ok_or_else(|| invalid("southward capability is not registered"))?;
        if !definition.platforms.iter().any(|platform| {
            std::mem::discriminant(platform) == std::mem::discriminant(&BinaryOsType::current())
        }) {
            return Err(invalid("capability is not supported on this platform"));
        }
        if definition.requires_ready && !target.ready {
            return Err(NGError::ServiceUnavailable);
        }
        let reservation =
            self.reserve(definition.max_request_bytes, definition.max_response_bytes)?;
        let operation_deadline = started
            .checked_add(Duration::from_millis(definition.timeout_ms))
            .ok_or_else(|| invalid("capability deadline overflow"))?;
        let deadline = deadline.map_or(operation_deadline, |deadline| {
            deadline.min(operation_deadline)
        });
        let session = self
            .before_deadline(deadline, async {
                self.authentication
                    .session_lease(&principal)
                    .await
                    .map_err(NGError::from)
            })
            .await?;
        if !self
            .before_deadline(deadline, self.allowed(&principal, &definition))
            .await?
        {
            return Err(AuthError::Forbidden.into());
        }
        if cancelled.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        self.fence(resource, &target)?;
        let context = Context::new(deadline, self.stopped.clone(), reservation)?;
        context.check().map_err(NGError::from)?;
        let max_request_bytes = definition.max_request_bytes;
        Ok(Box::new(PreparedCapability {
            owner: self.owner.upgrade().ok_or(NGError::ServiceUnavailable)?,
            target,
            definition_index,
            max_request_bytes,
            resource,
            principal,
            session,
            cancelled,
            context,
            completed: false,
        }))
    }
}

struct BoundCapabilities {
    owner: Arc<CapabilityOwner>,
    target: Arc<Target>,
    resource: CapabilityTarget,
    definitions: Vec<usize>,
    principal: AuthenticatedPrincipal,
    session: Arc<ng_gateway_domain::authentication::AuthenticatedSessionLease>,
    deadline: Instant,
    cancelled: Cancellation,
}

impl BoundCapabilities {
    fn selected(&self) -> impl Iterator<Item = NGResult<BorrowedDefinition<'_>>> {
        self.definitions
            .iter()
            .map(|index| self.target.definition(*index))
    }
}
impl Drop for BoundCapabilities {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}
#[async_trait]
impl CapabilityBinding for BoundCapabilities {
    fn configuration_revision(&self) -> u64 {
        self.target.revision
    }
    fn check_runtime(&self) -> NGResult<()> {
        if self.cancelled.is_cancelled() || self.owner.stopped.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        if Instant::now() >= self.deadline {
            return Err(NGError::Timeout(Duration::ZERO));
        }
        if self.session.cancellation.is_cancelled() {
            return Err(AuthError::InvalidSession.into());
        }
        self.owner.fence(self.resource, &self.target)?;
        let current = self.owner.target(self.resource)?;
        let requires_ready = self.selected().try_fold(false, |required, definition| {
            let definition = definition?;
            Ok::<_, NGError>(required || definition.requires_ready)
        })?;
        if requires_ready && !current.ready {
            return Err(NGError::ServiceUnavailable);
        }
        self.owner.fence(self.resource, &self.target)
    }
    async fn verify(&self) -> NGResult<ng_gateway_domain::authentication::AuthorizationDecision> {
        self.check_runtime()?;
        let permission = Permission::All(
            self.selected()
                .map(|definition| {
                    definition.map(|definition| CapabilityOwner::permission(&definition))
                })
                .collect::<NGResult<Vec<_>>>()?,
        );
        let mut changes = self.owner.authentication.policy_events();
        let decision = loop {
            let decision = self.owner.before_deadline(self.deadline, async {
                tokio::select! { biased;
                    _ = self.cancelled.cancelled() => Err(NGError::ServiceUnavailable),
                    decision = self.owner.authentication.authorize(self.principal.user_id, self.principal.credential_generation, &permission) => decision.map_err(NGError::from),
                }
            }).await?;
            if !decision.allowed {
                return Err(AuthError::Forbidden.into());
            }
            if *changes.borrow_and_update() == decision.policy_revision {
                break decision;
            }
        };
        if self.cancelled.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        if self.session.cancellation.is_cancelled() {
            return Err(AuthError::InvalidSession.into());
        }
        self.check_runtime()?;
        Ok(decision)
    }
    async fn admit(&self, capability_id: String) -> NGResult<Box<dyn CapabilityInvocation>> {
        self.verify().await?;
        let selected = self.selected().try_fold(false, |selected, definition| {
            let definition = definition?;
            Ok::<_, NGError>(selected || definition.id == capability_id)
        })?;
        if !selected {
            return Err(invalid(
                "capability was not selected for this captured binding",
            ));
        }
        self.owner
            .prepare(
                self.resource,
                Arc::clone(&self.target),
                capability_id,
                self.principal.clone(),
                Some(self.deadline),
                self.cancelled.clone(),
            )
            .await
    }
}

struct PreparedCapability {
    owner: Arc<CapabilityOwner>,
    target: Arc<Target>,
    definition_index: usize,
    max_request_bytes: usize,
    resource: CapabilityTarget,
    principal: AuthenticatedPrincipal,
    session: Arc<ng_gateway_domain::authentication::AuthenticatedSessionLease>,
    context: Context,
    cancelled: Cancellation,
    completed: bool,
}
impl Drop for PreparedCapability {
    fn drop(&mut self) {
        if !self.completed {
            self.context.cancellation().cancel();
        }
    }
}
#[async_trait]
impl CapabilityInvocation for PreparedCapability {
    fn max_request_bytes(&self) -> usize {
        self.max_request_bytes
    }
    fn deadline(&self) -> Instant {
        self.context.deadline()
    }
    async fn execute(mut self: Box<Self>, request: bytes::Bytes) -> NGResult<CapabilityResult> {
        self.context.check().map_err(NGError::from)?;
        if self.cancelled.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        if request.len() > self.max_request_bytes {
            return Err(capacity("capability input bytes"));
        }
        self.owner.fence(self.resource, &self.target)?;
        let (sender, receiver) = {
            #[cfg(all(test, target_os = "macos"))]
            let _phase = cold_allocation_tests::phase("Core.reply-channel");
            oneshot::channel()
        };
        {
            #[cfg(all(test, target_os = "macos"))]
            let _phase_guard;
            #[cfg(all(test, target_os = "macos"))]
            let mut tasks =
                cold_allocation_tests::in_phase("Core.registry-lock", self.owner.tasks.lock())
                    .await;
            #[cfg(not(all(test, target_os = "macos")))]
            let mut tasks = self.owner.tasks.lock().await;
            #[cfg(all(test, target_os = "macos"))]
            {
                _phase_guard = cold_allocation_tests::phase("Core.registry-spawn-and-release");
            }
            self.owner.reap_completed(&mut tasks);
            if self.owner.stopping.load(Ordering::Acquire) {
                return Err(NGError::ServiceUnavailable);
            }
            let native_target = self.target.native.clone();
            let native = self.context.child().map_err(NGError::from)?;
            let cancelled = self.cancelled.clone();
            let revoked = self.session.cancellation.clone();
            let authentication = Arc::clone(&self.owner.authentication);
            let principal = self.principal.clone();
            let target = Arc::clone(&self.target);
            let definition_index = self.definition_index;
            tasks.try_spawn_on(&self.owner.runtime, move || async move {
                let mut changes=authentication.policy_events();
                let work=async {
                    let definition = target.definition(definition_index)?;
                    loop {
                        let decision=authentication.authorize(principal.user_id,principal.credential_generation,&CapabilityOwner::permission(&definition)).await?;
                        if !decision.allowed{return Err(AuthError::Forbidden.into());}
                        if *changes.borrow_and_update()==decision.policy_revision{break;}
                    }
                    native.check().map_err(NGError::from)?;
                    let permission_revoked=async {
                        loop {
                            changes.changed().await.map_err(|_|NGError::ServiceUnavailable)?;
                            if !authentication.authorize(principal.user_id,principal.credential_generation,&CapabilityOwner::permission(&definition)).await?.allowed{return Err::<(),NGError>(AuthError::Forbidden.into());}
                        }
                    };
                    let observation = async {
                        if let (CAPABILITY_PUBLIC_CERTIFICATE_BOOT, Some(certificate)) = (definition.id, &target.boot_certificate) {
                            serde_json::from_slice::<()>(&request).map_err(|_| NGError::ConfigurationError(
                                "OPC UA client certificate capability expects a null request".into(),
                            ))?;
                            let public = serde_json::from_slice::<&serde_json::value::RawValue>(&certificate[..])?;
                            return native.respond(public).map_err(NGError::from);
                        }
                        native_target.invoke(definition.id,request,native.clone()).await
                    };
                    tokio::select!{biased;
                        _=revoked.cancelled()=>{native.cancellation().cancel();Err(AuthError::InvalidSession.into())},
                        denied=permission_revoked=>{native.cancellation().cancel();denied.and_then(|_|Err(NGError::ServiceUnavailable))},
                        _=native_target.retired()=>{native.cancellation().cancel();Err(NGError::ServiceUnavailable)},
                        response=native.observe(observation)=>response,
                    }
                };
                let result = tokio::select! { biased;
                    _ = cancelled.cancelled() => { native.cancellation().cancel(); Err(NGError::ServiceUnavailable) },
                    _ = native.cancellation().cancelled() => Err(NGError::ServiceUnavailable),
                    _ = tokio::time::sleep_until(native.deadline().into()) => {
                        native.cancellation().cancel();
                        Err(NGError::Timeout(Duration::ZERO))
                    },
                    result = work => result,
                };
                if sender.send(result).is_err(){debug!("capability completed after observer left");}
            }).map_err(|_| capacity("capability observation task storage"))?;
        }
        let result = self
            .context
            .observe(async {
                receiver
                    .await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))
            })
            .await
            .map_err(driver_error)?;
        let response = result?;
        self.owner.fence(self.resource, &self.target)?;
        if self.session.cancellation.is_cancelled()
            || !self
                .owner
                .before_deadline(
                    self.context.deadline(),
                    self.owner.allowed(
                        &self.principal,
                        &self.target.definition(self.definition_index)?,
                    ),
                )
                .await?
        {
            return Err(AuthError::Forbidden.into());
        }
        let publication = Arc::new(Publication {
            binding: BoundCapabilities {
                owner: Arc::clone(&self.owner),
                target: Arc::clone(&self.target),
                resource: self.resource,
                definitions: vec![self.definition_index],
                principal: self.principal.clone(),
                session: Arc::clone(&self.session),
                deadline: self.context.deadline(),
                cancelled: self
                    .cancelled
                    .request()
                    .map_err(|_| capacity("capability publication cancellation"))?,
            },
            context: self.context.clone(),
            verified_revision: AtomicI64::new(-1),
            policy: self.owner.authentication.policy_events(),
            native_active: AtomicBool::new(false),
        });
        publication.verify().await?;
        let result = CapabilityResult::new(response, publication)?;
        self.completed = true;
        Ok(result)
    }
}

/// Exact authority, target and admission survive with the response's last actual consumer.
struct Publication {
    binding: BoundCapabilities,
    context: Context,
    verified_revision: AtomicI64,
    policy: tokio::sync::watch::Receiver<i64>,
    native_active: AtomicBool,
}
impl NativePublication for Publication {
    fn native_active(&self) -> &AtomicBool {
        &self.native_active
    }
}
impl Drop for Publication {
    fn drop(&mut self) {
        self.context.cancellation().cancel();
    }
}
#[async_trait]
impl ObservationPublication for Publication {
    fn spawn_blocking(
        self: Arc<Self>,
        work: BlockingWork,
    ) -> NGResult<AdmittedFuture<'static, NGResult<()>>> {
        let owner = Arc::clone(&self.binding.owner);
        owner.spawn_blocking(self, work)
    }
    fn context(&self) -> &Context {
        &self.context
    }
    fn host_budget(&self) -> &ByteBudget {
        &self.binding.owner.bytes
    }
    fn check(&self) -> NGResult<()> {
        self.binding.check_runtime()?;
        self.context.check()?;
        if *self.policy.borrow() != self.verified_revision.load(Ordering::Acquire) {
            return Err(AuthError::Forbidden.into());
        }
        Ok(())
    }
    async fn verify(&self) -> NGResult<()> {
        self.binding.check_runtime()?;
        self.context.check()?;
        let decision = self.binding.verify().await?;
        self.verified_revision
            .store(decision.policy_revision, Ordering::Release);
        self.check()
    }
    fn revoked(
        self: Arc<Self>,
    ) -> ng_gateway_domain::error::NGResult<
        ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>,
    > {
        let budget = self.host_budget().clone();
        ng_gateway_runtime::admission::future::AdmittedFuture::new(&budget, move || async move {
            if self.check().is_err() {
                return;
            }
            let mut policy = self.policy.clone();
            tokio::select! { biased;
                _ = self.context.cancellation().cancelled() => {},
                _ = self.binding.session.cancellation.cancelled() => {},
                _ = self.binding.cancelled.cancelled() => {},
                _ = self.binding.owner.stopped.cancelled() => {},
                _ = self.binding.target.native.retired() => {},
                _ = policy.changed() => {},
                _ = tokio::time::sleep_until(self.context.deadline().into()) => {},
            }
        })
        .ok_or_else(|| {
            ng_gateway_domain::error::NGError::ResourceExhausted(
                "publication revocation future".into(),
            )
        })
    }
}
impl CapabilityPublication for Publication {
    fn configuration_revision(&self) -> u64 {
        self.binding.target.revision
    }
}

fn invalid(reason: &str) -> NGError {
    NGError::ConfigurationError(reason.into())
}
fn capacity(resource: &str) -> NGError {
    NGError::ResourceExhausted(resource.into())
}
fn driver_error(error: DriverError) -> NGError {
    match error {
        DriverError::CapabilityNotSupported { .. } | DriverError::ConfigurationError(_) => {
            invalid(&error.to_string())
        }
        DriverError::ServiceUnavailable => NGError::ServiceUnavailable,
        DriverError::ResourceExhausted { resource } => NGError::ResourceExhausted(resource),
        DriverError::Timeout(duration) => NGError::Timeout(duration),
        other => NGError::DriverError(other.to_string()),
    }
}

/// Preserve native northward failure classes at the host observation boundary.
fn northward_error(error: ng_gateway_sdk::error::NorthwardError) -> NGError {
    match error {
        ng_gateway_sdk::error::NorthwardError::ResourceExhausted { resource } => {
            NGError::ResourceExhausted(resource)
        }
        ng_gateway_sdk::error::NorthwardError::NotConnected => NGError::ServiceUnavailable,
        ng_gateway_sdk::error::NorthwardError::Timeout { timeout_ms, .. } => {
            NGError::Timeout(Duration::from_millis(timeout_ms))
        }
        other => NGError::Error(other.to_string()),
    }
}
