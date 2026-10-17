//! Host-owned registered observation dispatch, admission and exact runtime fences.

use super::NGSouthwardManager;
use async_trait::async_trait;
use ng_gateway_error::{auth::AuthError, NGError, NGResult};
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::capability::{
        CapabilityBinding, CapabilityDefinition, CapabilityInventory, CapabilityInvocation,
        CapabilityResourcePermission, CapabilityResult, SouthwardCapabilities,
    },
    settings::CapabilitySettings,
};
use ng_gateway_sdk::{
    bin_inspect::BinaryOsType,
    error::DriverError,
    southward::{
        capability::{Context, Definition, ResponseReservation},
        Driver,
    },
    supervision::state::Phase,
};
use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Captured immutable factory/driver pair belongs to the installed runtime.
struct Target {
    revision: u64,
    driver: Arc<dyn Driver>,
    definitions: &'static [Definition],
    ready: bool,
}
struct Reservation {
    count: OwnedSemaphorePermit,
    bytes: OwnedSemaphorePermit,
    response_limit: usize,
}
impl ResponseReservation for Reservation {
    fn response_limit(&self) -> usize {
        self.response_limit
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        debug_assert!(self.count.num_permits() == 1);
        debug_assert!(self.bytes.num_permits() >= self.response_limit);
    }
}

/// Every operation is count/byte admitted and remains joined after its caller leaves.
pub(crate) struct CapabilityOwner {
    owner: Weak<Self>,
    runtime: Handle,
    manager: Arc<NGSouthwardManager>,
    authentication: Arc<dyn AuthenticationAuthority>,
    settings: CapabilitySettings,
    count: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    tasks: Mutex<JoinSet<()>>,
    stopping: AtomicBool,
    stopped: CancellationToken,
    failures: StdMutex<Vec<String>>,
}
impl CapabilityOwner {
    pub(crate) fn new(
        runtime: Handle,
        manager: Arc<NGSouthwardManager>,
        authentication: Arc<dyn AuthenticationAuthority>,
        settings: CapabilitySettings,
    ) -> NGResult<Arc<Self>> {
        settings.validate()?;
        Ok(Arc::new_cyclic(|owner| Self {
            owner: owner.clone(),
            runtime,
            manager,
            authentication,
            count: Arc::new(Semaphore::new(settings.max_pending)),
            bytes: Arc::new(Semaphore::new(settings.max_pending_bytes)),
            settings,
            tasks: Mutex::new(JoinSet::new()),
            stopping: AtomicBool::new(false),
            stopped: CancellationToken::new(),
            failures: StdMutex::new(Vec::new()),
        }))
    }
    fn target(&self, channel_id: i32) -> NGResult<Arc<Target>> {
        let channel = self
            .manager
            .runtime
            .index
            .channels
            .get(&channel_id)
            .ok_or_else(|| {
                NGError::ConfigurationError(format!(
                    "channel {channel_id} has no installed runtime"
                ))
            })?;
        let definitions = channel.driver_factory.capabilities();
        if definitions.len() > 16 {
            return Err(invalid(
                "driver capability registration count exceeds policy",
            ));
        }
        let mut names = BTreeSet::new();
        for definition in definitions {
            definition.validate().map_err(driver_error)?;
            if !names.insert(definition.id) {
                return Err(invalid("driver capability identifier is registered twice"));
            }
        }
        Ok(Arc::new(Target {
            revision: channel.configuration_revision,
            driver: Arc::clone(&channel.driver),
            definitions,
            ready: channel.state.phase == Phase::Connected,
        }))
    }
    fn fence(&self, channel_id: i32, target: &Target) -> NGResult<()> {
        if self
            .manager
            .runtime
            .index
            .channels
            .get(&channel_id)
            .is_some_and(|channel| {
                channel.configuration_revision == target.revision
                    && Arc::ptr_eq(&channel.driver, &target.driver)
            })
        {
            return Ok(());
        }
        Err(NGError::ConfigurationConflict(
            "channel runtime changed during capability observation".into(),
        ))
    }
    fn permission(definition: &Definition) -> Permission {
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
        definition: &Definition,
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
        if self.stopping.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        let bytes = request_bytes
            .checked_add(response_bytes)
            .filter(|size| *size <= self.settings.max_pending_bytes)
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or_else(|| capacity("southward capability request/response bytes"))?;
        let count = Arc::clone(&self.count)
            .try_acquire_owned()
            .map_err(|_| capacity("southward capability operations"))?;
        let bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(bytes)
            .map_err(|_| capacity("southward capability retained bytes"))?;
        Ok(Arc::new(Reservation {
            count,
            bytes,
            response_limit: response_bytes,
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
    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.stopping.store(true, Ordering::Release);
        self.stopped.cancel();
        let mut tasks = self.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                self.record_failure(error.to_string());
            }
        }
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
impl SouthwardCapabilities for CapabilityOwner {
    async fn inventory(
        &self,
        channel_id: i32,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<CapabilityResult> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(5);
        let reservation = self.reserve(0, self.settings.max_pending_bytes.min(2 * 1024 * 1024))?;
        let session = self
            .before_deadline(deadline, async {
                self.authentication
                    .session_lease(&principal)
                    .await
                    .map_err(NGError::from)
            })
            .await?;
        let target = self.target(channel_id)?;
        let mut definitions = Vec::new();
        for definition in target.definitions {
            if definition.platforms.iter().any(|platform| {
                std::mem::discriminant(platform) == std::mem::discriminant(&BinaryOsType::current())
            }) && self
                .before_deadline(deadline, self.allowed(&principal, definition))
                .await?
            {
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
                        .map(ng_gateway_models::enums::common::OsType::from)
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
        self.fence(channel_id, &target)?;
        let context = Context::new(deadline, session.cancellation.clone(), reservation);
        let response = context
            .respond(&CapabilityInventory {
                configuration_revision: target.revision.to_string(),
                definitions,
            })
            .map_err(driver_error)?;
        Ok(CapabilityResult {
            configuration_revision: target.revision,
            payload: response.body,
        })
    }
    async fn bind(
        &self,
        channel_id: i32,
        capability_ids: Vec<String>,
        expected_revision: ng_gateway_models::domain::configuration::ConfigurationRevision,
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
        let target = self.target(channel_id)?;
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
            let definition = *target
                .definitions
                .iter()
                .find(|definition| definition.id == id)
                .ok_or_else(|| invalid("captured capability is not registered"))?;
            if !definition.platforms.iter().any(|platform| {
                std::mem::discriminant(platform) == std::mem::discriminant(&BinaryOsType::current())
            }) {
                return Err(invalid(
                    "captured capability is not supported on this platform",
                ));
            }
            definitions.push(definition);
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
            channel_id,
            definitions,
            principal,
            session,
            deadline,
            cancelled: cancelled.child_token(),
        };
        binding.verify().await?;
        Ok(Box::new(binding))
    }
    async fn admit(
        &self,
        channel_id: i32,
        capability_id: String,
        expected_revision: ng_gateway_models::domain::configuration::ConfigurationRevision,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<Box<dyn CapabilityInvocation>> {
        let target = self.target(channel_id)?;
        if target.revision != u64::from(expected_revision) {
            return Err(NGError::ConfigurationConflict(
                "capability inventory revision changed".into(),
            ));
        }
        self.prepare(
            channel_id,
            target,
            capability_id,
            principal,
            None,
            &self.stopped,
        )
        .await
    }
}

impl CapabilityOwner {
    async fn prepare(
        &self,
        channel_id: i32,
        target: Arc<Target>,
        capability_id: String,
        principal: AuthenticatedPrincipal,
        deadline: Option<Instant>,
        cancelled: &CancellationToken,
    ) -> NGResult<Box<dyn CapabilityInvocation>> {
        let started = Instant::now();
        self.fence(channel_id, &target)?;
        let definition = *target
            .definitions
            .iter()
            .find(|definition| definition.id == capability_id)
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
        self.fence(channel_id, &target)?;
        let context = Context::new(deadline, self.stopped.child_token(), reservation);
        context.check().map_err(driver_error)?;
        Ok(Box::new(PreparedCapability {
            owner: self.owner.upgrade().ok_or(NGError::ServiceUnavailable)?,
            target,
            definition,
            channel_id,
            principal,
            session,
            cancelled: cancelled.clone(),
            context,
        }))
    }
}

struct BoundCapabilities {
    owner: Arc<CapabilityOwner>,
    target: Arc<Target>,
    channel_id: i32,
    definitions: Vec<Definition>,
    principal: AuthenticatedPrincipal,
    session: Arc<ng_gateway_models::authentication::AuthenticatedSessionLease>,
    deadline: Instant,
    cancelled: CancellationToken,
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
        self.owner.fence(self.channel_id, &self.target)?;
        let current = self.owner.target(self.channel_id)?;
        if self
            .definitions
            .iter()
            .any(|definition| definition.requires_ready)
            && !current.ready
        {
            return Err(NGError::ServiceUnavailable);
        }
        self.owner.fence(self.channel_id, &self.target)
    }
    async fn verify(&self) -> NGResult<ng_gateway_models::authentication::AuthorizationDecision> {
        self.check_runtime()?;
        let permission = Permission::All(
            self.definitions
                .iter()
                .map(CapabilityOwner::permission)
                .collect(),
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
        if !self
            .definitions
            .iter()
            .any(|definition| definition.id == capability_id)
        {
            return Err(invalid(
                "capability was not selected for this captured binding",
            ));
        }
        self.owner
            .prepare(
                self.channel_id,
                Arc::clone(&self.target),
                capability_id,
                self.principal.clone(),
                Some(self.deadline),
                &self.cancelled,
            )
            .await
    }
}

struct PreparedCapability {
    owner: Arc<CapabilityOwner>,
    target: Arc<Target>,
    definition: Definition,
    channel_id: i32,
    principal: AuthenticatedPrincipal,
    session: Arc<ng_gateway_models::authentication::AuthenticatedSessionLease>,
    context: Context,
    cancelled: CancellationToken,
}
impl Drop for PreparedCapability {
    fn drop(&mut self) {
        self.context.cancellation().cancel();
    }
}
#[async_trait]
impl CapabilityInvocation for PreparedCapability {
    fn max_request_bytes(&self) -> usize {
        self.definition.max_request_bytes
    }
    fn deadline(&self) -> Instant {
        self.context.deadline()
    }
    async fn execute(self: Box<Self>, request: bytes::Bytes) -> NGResult<CapabilityResult> {
        self.context.check().map_err(driver_error)?;
        if self.cancelled.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        if request.len() > self.definition.max_request_bytes {
            return Err(capacity("capability input bytes"));
        }
        self.owner.fence(self.channel_id, &self.target)?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut tasks = self.owner.tasks.lock().await;
            while let Some(result) = tasks.try_join_next() {
                if let Err(error) = result {
                    self.owner.record_failure(error.to_string());
                }
            }
            if self.owner.stopping.load(Ordering::Acquire) {
                return Err(NGError::ServiceUnavailable);
            }
            let driver = Arc::clone(&self.target.driver);
            let native = self.context.child();
            let cancelled = self.cancelled.clone();
            let revoked = self.session.cancellation.clone();
            let authentication = Arc::clone(&self.owner.authentication);
            let principal = self.principal.clone();
            let definition = self.definition;
            tasks.spawn_on(async move {
                let mut changes=authentication.policy_events();
                let work=async {
                    loop {
                        let decision=authentication.authorize(principal.user_id,principal.credential_generation,&CapabilityOwner::permission(&definition)).await?;
                        if !decision.allowed{return Err(AuthError::Forbidden.into());}
                        if *changes.borrow_and_update()==decision.policy_revision{break;}
                    }
                    native.check().map_err(driver_error)?;
                    let permission_revoked=async {
                        loop {
                            changes.changed().await.map_err(|_|NGError::ServiceUnavailable)?;
                            if !authentication.authorize(principal.user_id,principal.credential_generation,&CapabilityOwner::permission(&definition)).await?.allowed{return Err::<(),NGError>(AuthError::Forbidden.into());}
                        }
                    };
                    tokio::select!{biased;
                        _=revoked.cancelled()=>{native.cancellation().cancel();Err(AuthError::InvalidSession.into())},
                        denied=permission_revoked=>{native.cancellation().cancel();denied.and_then(|_|Err(NGError::ServiceUnavailable))},
                        response=native.observe(driver.invoke_capability(definition.id,request,native.clone()))=>response.map_err(driver_error),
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
            },&self.owner.runtime);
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
        let response = self.context.retain(result?).map_err(driver_error)?;
        self.owner.fence(self.channel_id, &self.target)?;
        if self.session.cancellation.is_cancelled()
            || !self
                .owner
                .before_deadline(
                    self.context.deadline(),
                    self.owner.allowed(&self.principal, &self.definition),
                )
                .await?
        {
            return Err(AuthError::Forbidden.into());
        }
        Ok(CapabilityResult {
            configuration_revision: self.target.revision,
            payload: response.body,
        })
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
