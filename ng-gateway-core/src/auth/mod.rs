//! Host-owned authentication work, durable sessions and current authorization.

use bcrypt::HashParts;
use ng_gateway_utils::hash as ng_gateway_utils_hash;
use watch::{Receiver, Sender};
mod bootstrap;
mod policy;
mod quota;
mod rate;
mod session_quota;
#[cfg(test)]
#[path = "../../tests/unit/auth.rs"]
pub(crate) mod tests;

use self::{
    quota::{AuthPermit, AuthQuota, Lane},
    session_quota::SessionQuota,
};
use crate::{allocation_observation::Attribution, auth::rate::LoginAdmission};
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use chrono::Utc;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use ng_gateway_domain::{
    authentication::{
        AuthenticatedPrincipal, AuthenticatedSessionLease, AuthenticationAuthority,
        AuthorizationDecision, ControlAuthorizationLease, DispatchAuthorization,
        EffectivePermissionProjection, IdentityMutation, Permission,
    },
    domain::{
        auth::{Claims, LoginAttempt, LoginOutcome},
        auth_session::{AuthenticationWriteLimits, SessionRegistration},
        resource_quota::{
            auth_admission::AuthAdmissionQuotaSnapshot,
            authorization_policy::AuthorizationPolicyQuotaSnapshot,
            login_admission::LoginAdmissionQuotaSnapshot,
            session_admission::{ActiveSessionQuotaSample, SessionAdmissionQuotaSnapshot},
            QuotaAmount,
        },
    },
    error::{auth::AuthError, NGError, NGResult},
    ports::authentication::AuthenticationStore,
    settings::{
        Authentication, AuthorizationPolicyQuotaLimits, Jwt, SessionAdmissionQuotaLimits, Settings,
    },
    web::input::RequestInput,
};
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget},
    allocation::BackingOwner,
    cpu::CpuPool,
};
use ng_gateway_sdk::{admission::ByteBudget as SessionBudget, cancellation::Authority};
use policy::{PolicyLimit, PolicyQuota, PolicySnapshot};
use std::{
    collections::HashMap,
    fmt::Debug,
    fs::File,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    mem,
    path::PathBuf,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, OnceLock, Weak,
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    fs,
    runtime::Handle,
    sync::{oneshot, watch, Mutex, Semaphore},
    task, time,
};
use uuid::Uuid;

struct Keys {
    ownership: Option<File>,
    encoding: EncodingKey,
    decoding: DecodingKey,
    dummy_hash: String,
}

impl Drop for Keys {
    fn drop(&mut self) {
        drop(self.ownership.take());
    }
}

struct Inner {
    store: Arc<dyn AuthenticationStore>,
    host_runtime: Handle,
    original_runtime: ByteBudget,
    cpu: Arc<CpuPool>,
    /// The existing process admission pays for each registered session cancellation root.
    session_budget: SessionBudget,
    jwt: Jwt,
    limits: Authentication,
    keys: OnceLock<Keys>,
    bootstrap_file: PathBuf,
    login_admission: StdMutex<LoginAdmission>,
    pending: Arc<Semaphore>,
    crypto: Arc<Semaphore>,
    quota: Arc<AuthQuota>,
    jobs: Mutex<TaskSet<()>>,
    closing: AtomicBool,
    stop_failure: StdMutex<Option<String>>,
    session_gate: Mutex<()>,
    sessions: StdMutex<HashMap<Uuid, Weak<AuthenticatedSessionLease>>>,
    session_quota: SessionQuota,
    /// Lock-free published immutable authorization graph read by WS hot paths.
    policy: ArcSwapOption<PolicySnapshot>,
    /// Serializes database policy reloads without blocking concurrent lock-free readers.
    policy_reload_gate: Mutex<()>,
    policy_quota: PolicyQuota,
    controls: StdMutex<Vec<Weak<ControlAuthorizationLease>>>,
    policy_events: Sender<i64>,
    control_ready: AtomicBool,
}

/// One gateway authentication owner, shared by all HTTP workers and stream owners.
#[derive(Clone)]
pub(crate) struct AuthenticationService {
    inner: Arc<Inner>,
}

impl AuthenticationService {
    pub(crate) async fn new(
        store: Arc<dyn AuthenticationStore>,
        settings: &Settings,
        host_runtime: Handle,
        original_runtime: ByteBudget,
        cpu: Arc<CpuPool>,
        startup_deadline: Instant,
    ) -> Result<Arc<Self>, AuthError> {
        settings.web.authentication.validate(&settings.web.jwt)?;
        let database_path = settings.db.sqlite.database_file();
        let database_path = fs::canonicalize(database_path).await.map_err(|error| {
            AuthError::Configuration(format!("database identity path: {error}"))
        })?;
        let mut identity_path = database_path.into_os_string();
        identity_path.push(".identity");
        let directory = PathBuf::from(identity_path);
        let external_key = settings
            .web
            .jwt
            .signing_key_file
            .as_ref()
            .map(|path| settings.paths().resolve(path));
        let (events, _) = watch::channel(0);
        let jobs = TaskSet::new(&original_runtime, settings.web.authentication.max_pending)
            .map_err(|_| AuthError::Capacity)?;
        let session_budget =
            HostBudgetProvider::retained_sdk(&original_runtime).map_err(|_| AuthError::Capacity)?;
        let service = Arc::new(Self {
            inner: Arc::new(Inner {
                store,
                cpu,
                host_runtime,
                original_runtime,
                session_budget,
                jwt: settings.web.jwt.clone(),
                limits: settings.web.authentication.clone(),
                keys: OnceLock::new(),
                bootstrap_file: directory.join("bootstrap-admin.json"),
                login_admission: StdMutex::new(LoginAdmission::new(
                    (&settings.web.authentication).into(),
                    Instant::now(),
                )),
                pending: Arc::new(Semaphore::new(settings.web.authentication.max_pending)),
                crypto: Arc::new(Semaphore::new(
                    settings.web.authentication.max_crypto_workers,
                )),
                jobs: Mutex::new(jobs),
                quota: Arc::new(AuthQuota::new()),
                closing: AtomicBool::new(false),
                stop_failure: StdMutex::new(None),
                session_gate: Mutex::new(()),
                sessions: StdMutex::new(HashMap::new()),
                session_quota: SessionQuota::default(),
                policy: ArcSwapOption::empty(),
                policy_reload_gate: Mutex::new(()),
                policy_quota: PolicyQuota::default(),
                controls: StdMutex::new(Vec::new()),
                policy_events: events,
                control_ready: AtomicBool::new(false),
            }),
        });
        let initialize = Arc::clone(&service);
        service.owned(async move {
            let credential = initialize.inner.store.bootstrap_credential().await?;
            let installation_id = initialize.inner.store.boot_installation_id().await?;
            // A single admitted initialization owns this blocking job and its file lock.
            let mut material = task::spawn_blocking(move || bootstrap::prepare(&directory, external_key.as_deref(), installation_id, credential))
                .await.map_err(|error| AuthError::Unavailable(format!("identity initializer did not complete: {error}")))??;
            if let Some((user_id, old_hash, new_hash)) = material.bootstrap_update.take() {
                if !initialize.inner.store.install_bootstrap_hash(user_id, old_hash, new_hash, initialize.write_limits(Some(startup_deadline))).await? {
                    return Err(AuthError::Unavailable("administrator credential changed during bootstrap".into()));
                }
                tracing::info!(path = %material.bootstrap_file.display(), "One-time administrator credentials are stored in the private identity directory");
            }
            initialize.inner.store.bind_signing_identity(ng_gateway_utils_hash::sha256_hex(&material.key), initialize.write_limits(Some(startup_deadline))).await?;
            initialize.inner.keys.set(Keys { ownership: Some(material.ownership), encoding: EncodingKey::from_secret(&material.key), decoding: DecodingKey::from_secret(&material.key), dummy_hash: material.dummy_hash })
                .map_err(|_| AuthError::Unavailable("identity was initialized more than once".into()))?;
            initialize.refresh().await
        }).await?;
        Ok(service)
    }

    async fn owned<T: Send + 'static>(
        &self,
        operation: impl Future<Output = Result<T, AuthError>> + Send + 'static,
    ) -> Result<T, AuthError> {
        if self.inner.closing.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        let permit = Arc::clone(&self.inner.pending)
            .try_acquire_owned()
            .map_err(|_| {
                self.inner.quota.refuse(Lane::Request);
                AuthError::Capacity
            })?;
        let permit = self.inner.quota.admit(Lane::Request, permit);
        let (reply, receive) = oneshot::channel();
        let mut jobs = self.inner.jobs.lock().await;
        if self.inner.closing.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        while let Some(result) = jobs.try_join_next() {
            if let Err(error) = result {
                self.inner.closing.store(true, Ordering::Release);
                self.fail_closed();
                self.inner
                    .stop_failure
                    .lock()
                    .map_err(|_| unavailable())?
                    .replace(error.to_string());
                return Err(unavailable());
            }
        }
        jobs.try_spawn_on(&self.inner.host_runtime, move || async move {
            let operation_permit = permit;
            let result = operation.await;
            drop(operation_permit);
            drop(reply.send(result));
        })
        .map_err(|_| AuthError::Capacity)?;
        drop(jobs);
        receive.await.map_err(|_| unavailable())?
    }

    /// The registered authentication task retains typed input and both result branches.
    async fn owned_input<T, U, Make, Work>(
        &self,
        input: RequestInput<T>,
        make: Make,
    ) -> RequestInput<Result<U, AuthError>>
    where
        T: Send + 'static,
        U: Send + 'static,
        Make: FnOnce(T, RequestInput<()>, Instant) -> Work + Send + 'static,
        Work: Future<Output = Result<U, AuthError>> + Send + 'static,
    {
        let deadline = input
            .origin()
            .received_at()
            .checked_add(Duration::from_millis(self.inner.limits.request_timeout_ms))
            .map(|deadline| {
                input
                    .origin()
                    .deadline()
                    .map_or(deadline, |resource| resource.min(deadline))
            });
        let Some(deadline) = deadline else {
            return input.map(|_| Err(AuthError::InvalidRequest));
        };
        if !input
            .origin()
            .allocation_budget()
            .is_same_domain(&self.inner.original_runtime)
            || input.check().is_err()
            || Instant::now() >= deadline
        {
            return input.map(|_| Err(AuthError::Capacity));
        }
        let failed = input.context();
        let retained = input.context();
        match self
            .owned(async move { Ok(input.then(|value| make(value, retained, deadline)).await) })
            .await
        {
            Ok(result) => result,
            Err(error) => failed.map(|()| Err(error)),
        }
    }

    async fn crypto_slot(&self, deadline: Instant) -> Result<AuthPermit, AuthError> {
        let permit = time::timeout_at(
            deadline.into(),
            Arc::clone(&self.inner.crypto).acquire_owned(),
        )
        .await
        .map_err(|_| {
            self.inner.quota.refuse(Lane::Crypto);
            AuthError::Capacity
        })?
        .map_err(|_| unavailable())?;
        Ok(self.inner.quota.admit(Lane::Crypto, permit))
    }

    /// Fail before a file edit when even an idle startup cannot have enough backing.
    pub(crate) fn validate_registry_capacity(&self, max_pending: usize) -> NGResult<()> {
        let slots = TaskSet::<()>::storage_bytes(max_pending)?;
        if slots.saturating_add(ByteBudget::control_bytes()?) > self.inner.original_runtime.limit()
        {
            return Err(NGError::ConfigurationError(
                "Authentication job registry cannot fit the process runtime storage limit".into(),
            ));
        }
        Ok(())
    }

    /// Read the original accepted request and native credential work lanes.
    pub(crate) fn quota_snapshot(&self) -> AuthAdmissionQuotaSnapshot {
        let counts = self.inner.quota.sample();
        AuthAdmissionQuotaSnapshot {
            owner_id: self.inner.quota.id,
            policy_revision: QuotaAmount(1),
            sampled_at: SystemTime::now().into(),
            accepting: !self.inner.closing.load(Ordering::Acquire)
                && self.inner.keys.get().is_some(),
            requests: counts.requests.usage(self.inner.limits.max_pending),
            crypto: counts.crypto.usage(self.inner.limits.max_crypto_workers),
            request_timeout_ms: QuotaAmount(self.inner.limits.request_timeout_ms),
            refused_requests: QuotaAmount(counts.requests.refused()),
            refused_crypto_waits: QuotaAmount(counts.crypto.refused()),
        }
    }

    /// Sample login capacity without waiting behind an account table sweep.
    pub(crate) fn login_quota_snapshot(&self) -> Option<LoginAdmissionQuotaSnapshot> {
        let limiter = self.inner.login_admission.try_lock().ok()?;
        Some(limiter.sample(
            self.inner.quota.id,
            !self.inner.closing.load(Ordering::Acquire) && self.inner.keys.get().is_some(),
            Instant::now(),
        ))
    }

    /// Read the installed session policy and actual in-process registry.
    pub(crate) fn session_quota_snapshot(&self) -> SessionAdmissionQuotaSnapshot {
        self.inner.session_quota.installed(
            self.inner.quota.id,
            !self.inner.closing.load(Ordering::Acquire) && self.inner.keys.get().is_some(),
            SessionAdmissionQuotaLimits::from(&self.inner.limits),
            self.inner
                .sessions
                .try_lock()
                .ok()
                .map(|leases| leases.len()),
        )
    }

    /// Sample the actual persisted session count under the original quota predicate.
    pub(crate) async fn active_session_usage(&self) -> Option<ActiveSessionQuotaSample> {
        if self.inner.closing.load(Ordering::Acquire) {
            return None;
        }
        self.inner
            .session_quota
            .active_sessions(self.inner.store.as_ref(), self.inner.limits.max_sessions)
            .await
    }

    /// Observe the currently installed original authorization graph without locking.
    pub(crate) fn authorization_policy_snapshot(&self) -> Option<AuthorizationPolicyQuotaSnapshot> {
        let policy = self.inner.policy.load();
        self.inner.policy_quota.sample(
            self.inner.quota.id,
            !self.inner.closing.load(Ordering::Acquire)
                && self.inner.control_ready.load(Ordering::Acquire),
            policy.as_deref()?,
            AuthorizationPolicyQuotaLimits::from(&self.inner.limits),
        )
    }

    async fn verify_password(
        &self,
        password: String,
        hash: String,
        deadline: Instant,
        retained: RequestInput<()>,
    ) -> Result<bool, AuthError> {
        let parts = HashParts::from_str(&hash).map_err(|_| unavailable())?;
        if parts.get_cost() > 15 {
            return Err(AuthError::Configuration(
                "password verification cost exceeds the work budget".into(),
            ));
        }
        let permit = self.crypto_slot(deadline).await?;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        retained.check().map_err(|_| AuthError::Capacity)?;
        let verified = self
            .inner
            .cpu
            .submit(|| {
                move || {
                    let _admission = (permit, retained);
                    Ok(bcrypt::verify(password, &hash).map_err(|_| unavailable()))
                }
            })
            .map_err(cpu_admission)?
            .await
            .map_err(|_| unavailable())??;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        Ok(verified)
    }

    async fn hash_password(
        &self,
        password: String,
        deadline: Instant,
        retained: RequestInput<()>,
    ) -> Result<String, AuthError> {
        if password.chars().count() < 15
            || password.len() > 72
            || matches!(password.as_str(), "passwordpassword" | "adminadminadmin")
        {
            return Err(AuthError::InvalidRequest);
        }
        let permit = self.crypto_slot(deadline).await?;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        retained.check().map_err(|_| AuthError::Capacity)?;
        let hash = self
            .inner
            .cpu
            .submit(|| {
                move || {
                    let _admission = (permit, retained);
                    Ok(bcrypt::hash(password, 12).map_err(|_| unavailable()))
                }
            })
            .map_err(cpu_admission)?
            .await
            .map_err(|_| unavailable())??;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        Ok(hash)
    }

    async fn prepare_mutation(
        &self,
        mutation: &mut IdentityMutation,
        deadline: Instant,
        retained: &RequestInput<()>,
    ) -> Result<(), AuthError> {
        match mutation {
            IdentityMutation::CreateUser(user) => {
                if user.username.is_empty()
                    || user.username.len() > 512
                    || user.username.chars().count() > 128
                    || user.nickname.chars().count() > 128
                {
                    return Err(AuthError::InvalidRequest);
                }
                user.password = self
                    .hash_password(mem::take(&mut user.password), deadline, retained.context())
                    .await?;
            }
            IdentityMutation::ResetPassword { password, .. } => {
                *password = self
                    .hash_password(mem::take(password), deadline, retained.context())
                    .await?
            }
            IdentityMutation::CreateRole(role)
                if role.code.is_empty()
                    || role.code.len() > 128
                    || role.name.chars().count() > 128 =>
            {
                return Err(AuthError::InvalidRequest)
            }
            IdentityMutation::UpdateRole(role)
                if role.code.is_empty()
                    || role.code.len() > 128
                    || role.name.chars().count() > 128 =>
            {
                return Err(AuthError::InvalidRequest)
            }
            IdentityMutation::SetUserRoles { role_ids, .. } => {
                if role_ids.len() > self.inner.limits.max_policy_entries {
                    self.inner.policy_quota.refuse(PolicyLimit::Input);
                    return Err(AuthError::InvalidRequest);
                }
                if role_ids.iter().any(|id| *id <= 0) {
                    return Err(AuthError::InvalidRequest);
                }
                role_ids.sort_unstable();
                role_ids.dedup();
            }
            IdentityMutation::SetRolePermissions { permissions, .. } => {
                if permissions.len() > self.inner.limits.max_policy_entries {
                    self.inner.policy_quota.refuse(PolicyLimit::Input);
                    return Err(AuthError::Capacity);
                }
                let mut size = 0usize;
                for permission in permissions {
                    if !matches!(permission.kind.as_str(), "resource" | "scope")
                        || permission.resource.is_empty()
                        || permission.resource.len() > 256
                        || permission.operation.is_empty()
                        || permission.operation.len() > 64
                        || permission.kind == "scope" && permission.operation != "access"
                    {
                        return Err(AuthError::InvalidRequest);
                    }
                    size = size
                        .saturating_add(permission.resource.len())
                        .saturating_add(permission.operation.len())
                        .saturating_add(128);
                }
                if size > self.inner.limits.max_policy_bytes {
                    self.inner.policy_quota.refuse(PolicyLimit::Input);
                    return Err(AuthError::Capacity);
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn refresh_live(&self) -> Result<(), AuthError> {
        let live = self
            .inner
            .sessions
            .lock()
            .map_err(|_| unavailable())?
            .values()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        for lease in live {
            let id = Uuid::parse_str(&lease.principal.claims.jti)
                .map_err(|_| AuthError::InvalidSession)?;
            let current = self
                .inner
                .store
                .validate(
                    id,
                    principal_id(&lease.principal.claims)?,
                    lease.principal.claims.exp,
                    Utc::now().timestamp(),
                )
                .await;
            if !matches!(&current, Ok(Some(session)) if session.credential_generation == lease.principal.credential_generation && session.bootstrap_required == lease.principal.bootstrap_required)
            {
                self.inner.policy_events.send_if_modified(|_| {
                    lease.cancellation.cancel();
                    false
                });
            }
            if let Err(error) = current {
                self.fail_closed();
                return Err(error);
            }
        }
        self.current_policy().await?;
        Ok(())
    }

    fn fail_closed(&self) {
        self.inner.control_ready.store(false, Ordering::Release);
        self.inner.policy_events.send_modify(|revision| {
            self.inner.policy.store(None);
            *revision = -1;
        });
        if let Ok(sessions) = self.inner.sessions.lock() {
            for lease in sessions.values().filter_map(Weak::upgrade) {
                lease.cancellation.cancel();
            }
        }
        if let Ok(controls) = self.inner.controls.lock() {
            for lease in controls.iter().filter_map(Weak::upgrade) {
                lease.cancellation.cancel();
            }
        }
    }

    async fn current_policy(&self) -> Result<Arc<PolicySnapshot>, AuthError> {
        let result = Attribution::during("Auth.policy.load", self.load_policy()).await;
        if result.is_err() {
            self.fail_closed();
        }
        result
    }

    async fn load_policy(&self) -> Result<Arc<PolicySnapshot>, AuthError> {
        let _reload = self.inner.policy_reload_gate.lock().await;
        let current = self.inner.policy.load_full();
        let revision = self.inner.store.policy_revision().await?;
        let next = match current
            .as_ref()
            .filter(|snapshot| snapshot.revision == revision)
        {
            Some(snapshot) => Arc::clone(snapshot),
            None => Arc::new(PolicySnapshot::new(
                self.inner
                    .store
                    .authorization_snapshot(
                        self.inner.limits.max_policy_entries,
                        self.inner.limits.max_policy_bytes,
                    )
                    .await
                    .inspect_err(|error| {
                        if matches!(error, AuthError::Capacity) {
                            self.inner.policy_quota.refuse(PolicyLimit::GraphLoad);
                        }
                    })?,
            )?),
        };
        let mut controls = self.inner.controls.lock().map_err(|_| unavailable())?;
        controls.retain(|weak| {
            let Some(lease) = weak.upgrade() else { return false; };
            if !matches!(next.authorize(lease.user_id, lease.credential_generation, &lease.permission), Ok(decision) if decision.allowed) {
                lease.cancellation.cancel();
            }
            true
        });
        self.inner
            .control_ready
            .store(next.has_ready_administrator(), Ordering::Release);
        self.inner.policy_events.send_if_modified(|published| {
            let changed = *published != next.revision;
            if changed {
                self.inner.policy.store(Some(Arc::clone(&next)));
                *published = next.revision;
            }
            changed
        });
        self.inner.policy_quota.observe(&next);
        Ok(next)
    }

    fn write_limits(&self, deadline: Option<Instant>) -> AuthenticationWriteLimits {
        AuthenticationWriteLimits {
            deadline,
            max_policy_entries: self.inner.limits.max_policy_entries,
            max_policy_bytes: self.inner.limits.max_policy_bytes,
            max_sessions: self.inner.limits.max_sessions,
            max_sessions_per_user: self.inner.limits.max_sessions_per_user,
            max_lifetime_seconds: self.inner.jwt.ttl_seconds,
        }
    }

    async fn login_inner(
        &self,
        request: LoginAttempt,
        deadline: Instant,
        retained: &RequestInput<()>,
    ) -> Result<LoginOutcome, AuthError> {
        let username = request.username.ok_or(AuthError::InvalidRequest)?;
        let password = request.password.ok_or(AuthError::InvalidRequest)?;
        if request.request_id.is_nil()
            || username.is_empty()
            || username.len() > 512
            || username.chars().count() > 128
            || password.is_empty()
            || password.len() > 72
        {
            return Err(AuthError::InvalidRequest);
        }
        let credential = self.inner.store.credential(&username).await?;
        let keys = self.inner.keys.get().ok_or_else(unavailable)?;
        let hash = credential.as_ref().map_or_else(
            || keys.dummy_hash.clone(),
            |value| value.password_hash.clone(),
        );
        let demonstration = matches!(password.as_str(), "system_admin" | "admin" | "password");
        let verified = self
            .verify_password(password, hash, deadline, retained.context())
            .await?;
        let credential = credential
            .filter(|_| verified && !demonstration)
            .ok_or(AuthError::InvalidCredentials)?;
        let now = Utc::now().timestamp();
        let expires_at = now
            .checked_add(self.inner.jwt.ttl_seconds)
            .ok_or(AuthError::InvalidRequest)?;
        let issued = self
            .inner
            .store
            .issue(
                SessionRegistration {
                    session_id: Uuid::new_v4(),
                    request_id: request.request_id,
                    user_id: credential.user_id,
                    verified_password_hash: credential.password_hash,
                    now,
                    expires_at,
                },
                self.write_limits(Some(deadline)),
            )
            .await?;
        let session = self.inner.session_quota.resolve(issued)?;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        let claims = Claims {
            jti: session.session_id.to_string(),
            sub: format!("user:{}", session.user_id),
            iss: self.inner.jwt.issuer.clone(),
            aud: Some(vec![self.inner.jwt.audience.clone()]),
            exp: session.expires_at,
            nbf: session.created_at,
            iat: session.created_at,
            user_id: session.user_id.to_string(),
            username: session.username,
            access_token_expire: session.expires_at - session.created_at,
        };
        let token = jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &keys.encoding)
            .map_err(|_| unavailable())?;
        Ok(LoginOutcome {
            must_change_password: session.bootstrap_required,
            jti: claims.jti,
            sub: claims.sub,
            iss: claims.iss,
            aud: claims.aud,
            exp: claims.exp,
            nbf: claims.nbf,
            iat: claims.iat,
            user_id: claims.user_id,
            username: claims.username,
            token,
            access_token_expire: claims.access_token_expire,
        })
    }
}

#[async_trait]
impl AuthenticationAuthority for AuthenticationService {
    async fn login(
        &self,
        request: RequestInput<LoginAttempt>,
    ) -> RequestInput<Result<LoginOutcome, AuthError>> {
        let admission = self
            .inner
            .login_admission
            .lock()
            .map_err(|_| unavailable())
            .and_then(|mut admission| {
                admission.admit(
                    request
                        .username
                        .as_deref()
                        .ok_or(AuthError::InvalidRequest)?,
                    Instant::now(),
                )
            });
        if let Err(error) = admission {
            return request.map(|_| Err(error));
        }
        let service = self.clone();
        self.owned_input(request, move |request, retained, deadline| async move {
            service.login_inner(request, deadline, &retained).await
        })
        .await
    }

    async fn authenticate(&self, token: &str) -> Result<AuthenticatedPrincipal, AuthError> {
        if self.inner.closing.load(Ordering::Acquire) || token.len() > 8192 {
            return Err(AuthError::InvalidSession);
        }
        let keys = self.inner.keys.get().ok_or_else(unavailable)?;
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[&self.inner.jwt.issuer]);
        validation.set_audience(&[&self.inner.jwt.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "nbf", "sub"]);
        validation.validate_nbf = true;
        validation.leeway = 0;
        let mut claims = jsonwebtoken::decode::<Claims>(token, &keys.decoding, &validation)
            .map_err(|_| AuthError::InvalidSession)?
            .claims;
        let user_id = principal_id(&claims)?;
        let id = Uuid::parse_str(&claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let session = self
            .inner
            .store
            .validate(id, user_id, claims.exp, Utc::now().timestamp())
            .await?
            .ok_or(AuthError::InvalidSession)?;
        if claims.iat != session.created_at || claims.nbf != session.created_at {
            return Err(AuthError::InvalidSession);
        }
        claims.username = session.username;
        Ok(AuthenticatedPrincipal {
            user_id,
            claims,
            credential_generation: session.credential_generation,
            bootstrap_required: session.bootstrap_required,
        })
    }

    async fn logout(&self, principal: &AuthenticatedPrincipal) -> Result<(), AuthError> {
        let claims = &principal.claims;
        let id = Uuid::parse_str(&claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let user_id = principal_id(claims)?;
        let service = self.clone();
        self.owned(async move {
            let session_guard = service.inner.session_gate.lock().await;
            let result = service
                .inner
                .store
                .revoke(id, user_id, Utc::now().timestamp())
                .await;
            if let Some(lease) = service
                .inner
                .sessions
                .lock()
                .map_err(|_| unavailable())?
                .remove(&id)
                .and_then(|lease| lease.upgrade())
            {
                service.inner.policy_events.send_if_modified(|_| {
                    lease.cancellation.cancel();
                    false
                });
            }
            drop(session_guard);
            result
        })
        .await
    }

    async fn change_password(
        &self,
        principal: &AuthenticatedPrincipal,
        passwords: RequestInput<(String, String)>,
    ) -> RequestInput<Result<(), AuthError>> {
        let claims = &principal.claims;
        let (old_password, new_password) = &*passwords;
        if old_password.is_empty()
            || old_password.len() > 72
            || new_password.chars().count() < 15
            || new_password.len() > 72
            || matches!(
                new_password.as_str(),
                "system_admin" | "passwordpassword" | "adminadminadmin"
            )
            || old_password == new_password
        {
            return passwords.map(|_| Err(AuthError::InvalidRequest));
        }
        let user_id = match principal_id(claims) {
            Ok(id) => id,
            Err(error) => return passwords.map(|_| Err(error)),
        };
        let generation = principal.credential_generation;
        let principal_copy = principal.clone();
        let username = claims.username.clone();
        let service = self.clone();
        self.owned_input(passwords, move |(old_password, new_password), retained, deadline| async move {
            let credential = service.inner.store.credential(&username).await?.filter(|credential| credential.user_id == user_id && credential.generation == generation).ok_or(AuthError::InvalidSession)?;
            if !service.verify_password(old_password, credential.password_hash.clone(), deadline, retained.context()).await? { return Err(AuthError::InvalidCredentials); }
            let hash = service.hash_password(new_password, deadline, retained.context()).await?;
            let session_guard = service.inner.session_gate.lock().await;
            let session_id = Uuid::parse_str(&principal_copy.claims.jti).map_err(|_| AuthError::InvalidSession)?;
            service.inner.store.validate(session_id, user_id, principal_copy.claims.exp, Utc::now().timestamp()).await?.ok_or(AuthError::InvalidSession)?;
            retained.check().map_err(|_| AuthError::Capacity)?;
            let result = service.inner.store.change_password(user_id, credential.password_hash, hash, generation, service.write_limits(Some(deadline))).await;
            let refreshed = service.refresh_live().await;
            result?; refreshed?;
            if user_id == 1 {
                match fs::remove_file(&service.inner.bootstrap_file).await {
                    Ok(()) => {}, Err(error) if error.kind() == StdErrorKind::NotFound => {},
                    Err(error) => tracing::warn!(%error, "Obsolete bootstrap credential file could not be removed"),
                }
            }
            drop(session_guard);
            Ok(())
        }).await
    }

    async fn mutate(
        &self,
        principal: &AuthenticatedPrincipal,
        mutation: RequestInput<IdentityMutation>,
    ) -> RequestInput<Result<(), AuthError>> {
        let service = self.clone();
        let principal = principal.clone();
        self.owned_input(
            mutation,
            move |mut mutation, retained, deadline| async move {
                let permission = mutation.permission();
                if !service
                    .authorize(
                        principal.user_id,
                        principal.credential_generation,
                        &permission,
                    )
                    .await?
                    .allowed
                {
                    return Err(AuthError::Forbidden);
                }
                service
                    .prepare_mutation(&mut mutation, deadline, &retained)
                    .await?;
                let session_guard =
                    time::timeout_at(deadline.into(), service.inner.session_gate.lock())
                        .await
                        .map_err(|_| AuthError::Capacity)?;
                let decision = service.current_policy().await?.authorize(
                    principal.user_id,
                    principal.credential_generation,
                    &permission,
                )?;
                if !decision.allowed {
                    return Err(AuthError::Forbidden);
                }
                if Instant::now() >= deadline {
                    return Err(AuthError::Capacity);
                }
                retained.check().map_err(|_| AuthError::Capacity)?;
                let result = service
                    .inner
                    .store
                    .apply_identity(
                        &principal,
                        decision.policy_revision,
                        BackingOwner::new(mutation, retained.storage_credit().clone()),
                        service.write_limits(Some(deadline)),
                    )
                    .await
                    .inspect_err(|error| {
                        if matches!(error, AuthError::Capacity) {
                            service.inner.policy_quota.refuse(PolicyLimit::GraphWrite);
                        }
                    });
                // Even an uncertain commit cannot leave live authority based on an old snapshot.
                let refreshed = service.refresh_live().await;
                result?;
                drop(session_guard);
                refreshed
            },
        )
        .await
    }

    async fn authorize(
        &self,
        user_id: i32,
        credential_generation: i64,
        permission: &Permission,
    ) -> Result<AuthorizationDecision, AuthError> {
        if self.inner.closing.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        self.current_policy()
            .await?
            .authorize(user_id, credential_generation, permission)
    }

    fn effective_projection(
        &self,
        lease: &AuthenticatedSessionLease,
        permission: &Permission,
    ) -> Result<EffectivePermissionProjection, AuthError> {
        if self.inner.closing.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        if lease.cancellation.is_cancelled() || Utc::now().timestamp() >= lease.principal.claims.exp
        {
            return Err(AuthError::InvalidSession);
        }
        let policy = self.inner.policy.load();
        let snapshot = policy.as_deref().ok_or_else(unavailable)?;
        snapshot.effective_projection(
            lease.principal.user_id,
            lease.principal.credential_generation,
            permission,
        )
    }

    async fn session_lease(
        &self,
        principal: &AuthenticatedPrincipal,
    ) -> Result<Arc<AuthenticatedSessionLease>, AuthError> {
        let claims = &principal.claims;
        let id = Uuid::parse_str(&claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let user_id = principal_id(claims)?;
        let session_guard =
            Attribution::during("Auth.session.gate-lock", self.inner.session_gate.lock()).await;
        let validation = self
            .inner
            .store
            .validate(id, user_id, claims.exp, Utc::now().timestamp());
        let current = Attribution::during("Auth.session.validate", validation)
            .await?
            .ok_or(AuthError::InvalidSession)?;
        if current.credential_generation != principal.credential_generation
            || current.bootstrap_required != principal.bootstrap_required
        {
            return Err(AuthError::InvalidSession);
        }
        let _phase = Attribution::enter("Auth.session.entries-and-release");
        let mut sessions = self.inner.sessions.lock().map_err(|_| unavailable())?;
        sessions.retain(|_, lease| lease.strong_count() != 0);
        if let Some(lease) = sessions
            .get(&id)
            .and_then(Weak::upgrade)
            .filter(|lease| !lease.cancellation.is_cancelled())
        {
            return Ok(lease);
        }
        if sessions.len() >= self.inner.limits.max_sessions {
            self.inner.session_quota.refuse_lease_slot();
            return Err(AuthError::Capacity);
        }
        let lease = Arc::new(AuthenticatedSessionLease {
            principal: principal.clone(),
            cancellation: Authority::new(self.inner.session_budget.clone())
                .inspect_err(|_| self.inner.session_quota.refuse_lease_backing())
                .map_err(|_| AuthError::Capacity)?,
        });
        sessions.insert(id, Arc::downgrade(&lease));
        self.inner
            .session_quota
            .observe_lease_inserted(sessions.len());
        drop(sessions);
        drop(session_guard);
        Ok(lease)
    }

    async fn control_lease(
        &self,
        principal: &AuthenticatedPrincipal,
        permission: Permission,
        execution: Box<dyn Debug + Send + Sync>,
    ) -> Result<Arc<ControlAuthorizationLease>, AuthError> {
        // The gate also orders credential mutations against lease registration.
        let session_guard = self.inner.session_gate.lock().await;
        let id = Uuid::parse_str(&principal.claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let session = self
            .inner
            .store
            .validate(
                id,
                principal.user_id,
                principal.claims.exp,
                Utc::now().timestamp(),
            )
            .await?
            .ok_or(AuthError::InvalidSession)?;
        if session.credential_generation != principal.credential_generation
            || session.bootstrap_required
        {
            return Err(AuthError::Forbidden);
        }
        let policy = self.current_policy().await?;
        if !self.control_ready()
            || !policy
                .authorize(
                    principal.user_id,
                    principal.credential_generation,
                    &permission,
                )?
                .allowed
        {
            return Err(AuthError::Forbidden);
        }
        let mut controls = self.inner.controls.lock().map_err(|_| unavailable())?;
        controls.retain(|lease| lease.strong_count() != 0);
        let lease = Arc::new(ControlAuthorizationLease::new(
            principal, permission, execution,
        ));
        controls.push(Arc::downgrade(&lease));
        drop(controls);
        drop(session_guard);
        Ok(lease)
    }

    async fn dispatch_authorization(
        &self,
        lease: &ControlAuthorizationLease,
    ) -> Result<DispatchAuthorization, AuthError> {
        if self.inner.closing.load(Ordering::Acquire) || lease.cancellation.is_cancelled() {
            return Err(AuthError::Forbidden);
        }
        let decision = self.current_policy().await?.authorize(
            lease.user_id,
            lease.credential_generation,
            &lease.permission,
        )?;
        if !decision.allowed || lease.cancellation.is_cancelled() {
            lease.cancellation.cancel();
            return Err(AuthError::Forbidden);
        }
        Ok(DispatchAuthorization {
            user_id: lease.user_id,
            credential_generation: decision.credential_generation,
            policy_revision: decision.policy_revision,
        })
    }

    fn policy_events(&self) -> Receiver<i64> {
        self.inner.policy_events.subscribe()
    }

    async fn refresh(&self) -> Result<(), AuthError> {
        let session_guard = self.inner.session_gate.lock().await;
        let result = self.refresh_live().await;
        drop(session_guard);
        result
    }

    fn control_ready(&self) -> bool {
        !self.inner.closing.load(Ordering::Acquire)
            && self.inner.control_ready.load(Ordering::Acquire)
    }

    async fn stop(&self) -> Result<(), AuthError> {
        self.inner.closing.store(true, Ordering::Release);
        self.inner.pending.close();
        self.fail_closed();
        for lease in self
            .inner
            .sessions
            .lock()
            .map_err(|_| unavailable())?
            .values()
            .filter_map(Weak::upgrade)
        {
            lease.cancellation.cancel();
        }
        let mut jobs = self.inner.jobs.lock().await;
        while let Some(result) = jobs.join_next().await {
            if let Err(error) = result {
                self.inner
                    .stop_failure
                    .lock()
                    .map_err(|_| unavailable())?
                    .replace(error.to_string());
            }
        }
        jobs.close().map_err(|_| unavailable())?;
        if let Some(reason) = self
            .inner
            .stop_failure
            .lock()
            .map_err(|_| unavailable())?
            .as_ref()
        {
            return Err(AuthError::Unavailable(reason.clone()));
        }
        Ok(())
    }
}

fn principal_id(claims: &Claims) -> Result<i32, AuthError> {
    let id = claims
        .user_id
        .parse::<i32>()
        .map_err(|_| AuthError::InvalidSession)?;
    if id <= 0 || id.to_string() != claims.user_id || claims.sub != format!("user:{id}") {
        return Err(AuthError::InvalidSession);
    }
    Ok(id)
}

fn cpu_admission(error: IoError) -> AuthError {
    match error.kind() {
        StdErrorKind::WouldBlock | StdErrorKind::OutOfMemory => AuthError::Capacity,
        _ => unavailable(),
    }
}

fn unavailable() -> AuthError {
    AuthError::Unavailable("authentication owner is unavailable".into())
}
