//! Host-owned authentication work, durable sessions and current authorization.

mod bootstrap;
mod policy;
mod rate;
#[cfg(test)]
pub(crate) mod tests;

use async_trait::async_trait;
use chrono::Utc;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use ng_gateway_error::auth::AuthError;
use ng_gateway_models::{
    authentication::{
        AuthenticatedPrincipal, AuthenticatedSessionLease, AuthenticationAuthority,
        AuthorizationDecision, ControlAuthorizationLease, DispatchAuthorization, IdentityMutation,
        Permission,
    },
    domain::{
        auth::{Claims, LoginRequest, LoginResponse},
        auth_session::{SessionLimits, SessionRegistration},
    },
    settings::{Authentication, Jwt, NGDbConfig, Settings},
};
use ng_gateway_repository::{
    auth_identity::AuthIdentityRepository, auth_session::AuthSessionRepository as Sessions,
};
use policy::PolicySnapshot;
use sea_orm::DatabaseConnection;
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, watch, Mutex, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Keys {
    ownership: Option<std::fs::File>,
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
    db: DatabaseConnection,
    host_runtime: Handle,
    jwt: Jwt,
    limits: Authentication,
    keys: OnceLock<Keys>,
    bootstrap_file: PathBuf,
    login_admission: StdMutex<rate::LoginAdmission>,
    pending: Arc<Semaphore>,
    crypto: Arc<Semaphore>,
    jobs: Mutex<JoinSet<()>>,
    closing: AtomicBool,
    stop_failure: StdMutex<Option<String>>,
    session_gate: Mutex<()>,
    sessions: StdMutex<HashMap<Uuid, Weak<AuthenticatedSessionLease>>>,
    policy: Mutex<Option<Arc<PolicySnapshot>>>,
    controls: StdMutex<Vec<Weak<ControlAuthorizationLease>>>,
    max_control_leases: usize,
    policy_events: watch::Sender<i64>,
    control_ready: AtomicBool,
}

/// One gateway authentication owner, shared by all HTTP workers and stream owners.
#[derive(Clone)]
pub(crate) struct AuthenticationService {
    inner: Arc<Inner>,
}

impl AuthenticationService {
    pub(crate) async fn new(
        db: DatabaseConnection,
        settings: &Settings,
        host_runtime: Handle,
    ) -> Result<Arc<Self>, AuthError> {
        settings.web.authentication.validate(&settings.web.jwt)?;
        let database_path =
            PathBuf::from(settings.db.sqlite.db_dir()).join(settings.db.sqlite.db_path());
        let database_path = tokio::fs::canonicalize(database_path)
            .await
            .map_err(|error| {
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
            .map(PathBuf::from);
        let (events, _) = watch::channel(0);
        let service = Arc::new(Self {
            inner: Arc::new(Inner {
                db,
                host_runtime,
                jwt: settings.web.jwt.clone(),
                limits: settings.web.authentication.clone(),
                keys: OnceLock::new(),
                bootstrap_file: directory.join("bootstrap-admin.json"),
                login_admission: StdMutex::new(rate::LoginAdmission::new(
                    &settings.web.authentication,
                    Instant::now(),
                )),
                pending: Arc::new(Semaphore::new(settings.web.authentication.max_pending)),
                crypto: Arc::new(Semaphore::new(
                    settings.web.authentication.max_crypto_workers,
                )),
                jobs: Mutex::new(JoinSet::new()),
                closing: AtomicBool::new(false),
                stop_failure: StdMutex::new(None),
                session_gate: Mutex::new(()),
                sessions: StdMutex::new(HashMap::new()),
                policy: Mutex::new(None),
                controls: StdMutex::new(Vec::new()),
                max_control_leases: settings.general.control.max_pending,
                policy_events: events,
                control_ready: AtomicBool::new(false),
            }),
        });
        let initialize = Arc::clone(&service);
        service.owned(async move {
            let credential = Sessions::bootstrap_credential(&initialize.inner.db).await?;
            let installation_id = Sessions::boot_installation_id(&initialize.inner.db).await?;
            // A single admitted initialization owns this blocking job and its file lock.
            let material = tokio::task::spawn_blocking(move || bootstrap::prepare(&directory, external_key.as_deref(), installation_id, credential))
                .await.map_err(|error| AuthError::Unavailable(format!("identity initializer did not complete: {error}")))??;
            if let Some((user_id, old_hash, new_hash)) = &material.bootstrap_update {
                if !Sessions::install_bootstrap_hash(&initialize.inner.db, *user_id, old_hash, new_hash).await? {
                    return Err(AuthError::Unavailable("administrator credential changed during bootstrap".into()));
                }
                tracing::info!(path = %material.bootstrap_file.display(), "One-time administrator credentials are stored in the private identity directory");
            }
            Sessions::bind_signing_identity(&initialize.inner.db, &ng_gateway_utils::hash::sha256_bytes(&material.key)).await?;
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
            .map_err(|_| AuthError::Capacity)?;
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
        jobs.spawn_on(
            async move {
                let operation_permit = permit;
                let result = operation.await;
                drop(operation_permit);
                let _ = reply.send(result);
            },
            &self.inner.host_runtime,
        );
        drop(jobs);
        receive.await.map_err(|_| unavailable())?
    }

    async fn verify_password(
        &self,
        password: String,
        hash: String,
        deadline: Instant,
    ) -> Result<bool, AuthError> {
        let parts = bcrypt::HashParts::from_str(&hash).map_err(|_| unavailable())?;
        if parts.get_cost() > 15 {
            return Err(AuthError::Configuration(
                "password verification cost exceeds the work budget".into(),
            ));
        }
        let permit = tokio::time::timeout_at(
            deadline.into(),
            Arc::clone(&self.inner.crypto).acquire_owned(),
        )
        .await
        .map_err(|_| AuthError::Capacity)?
        .map_err(|_| unavailable())?;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        let verified = tokio::task::spawn_blocking(move || {
            let crypto_permit = permit;
            let result = bcrypt::verify(password, &hash)
                .map_err(|_| AuthError::Unavailable("credential verifier failed".into()));
            drop(crypto_permit);
            result
        })
        .await
        .map_err(|error| {
            AuthError::Unavailable(format!("credential verifier did not complete: {error}"))
        })??;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        Ok(verified)
    }

    async fn hash_password(
        &self,
        password: String,
        deadline: Instant,
    ) -> Result<String, AuthError> {
        if password.chars().count() < 15
            || password.len() > 72
            || matches!(password.as_str(), "passwordpassword" | "adminadminadmin")
        {
            return Err(AuthError::InvalidRequest);
        }
        let permit = tokio::time::timeout_at(
            deadline.into(),
            Arc::clone(&self.inner.crypto).acquire_owned(),
        )
        .await
        .map_err(|_| AuthError::Capacity)?
        .map_err(|_| unavailable())?;
        if Instant::now() >= deadline {
            return Err(AuthError::Capacity);
        }
        let hash = tokio::task::spawn_blocking(move || {
            let crypto_permit = permit;
            let result = bcrypt::hash(password, 12).map_err(|_| unavailable());
            drop(crypto_permit);
            result
        })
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
                    .hash_password(std::mem::take(&mut user.password), deadline)
                    .await?;
            }
            IdentityMutation::ResetPassword { password, .. } => {
                *password = self
                    .hash_password(std::mem::take(password), deadline)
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
                if role_ids.len() > self.inner.limits.max_policy_entries
                    || role_ids.iter().any(|id| *id <= 0)
                {
                    return Err(AuthError::InvalidRequest);
                }
                role_ids.sort_unstable();
                role_ids.dedup();
            }
            IdentityMutation::SetRolePermissions { permissions, .. } => {
                if permissions.len() > self.inner.limits.max_policy_entries {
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
            let current = Sessions::validate(
                &self.inner.db,
                id,
                principal_id(&lease.principal.claims)?,
                lease.principal.claims.exp,
                Utc::now().timestamp(),
            )
            .await;
            if !matches!(&current, Ok(Some(session)) if session.credential_generation == lease.principal.credential_generation && session.bootstrap_required == lease.principal.bootstrap_required)
            {
                lease.cancellation.cancel();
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
        self.inner.policy_events.send_replace(-1);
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
        let result = self.load_policy().await;
        if result.is_err() {
            self.fail_closed();
        }
        result
    }

    async fn load_policy(&self) -> Result<Arc<PolicySnapshot>, AuthError> {
        let mut current = self.inner.policy.lock().await;
        let revision = Sessions::policy_revision(&self.inner.db).await?;
        let next = match current
            .as_ref()
            .filter(|snapshot| snapshot.revision == revision)
        {
            Some(snapshot) => Arc::clone(snapshot),
            None => Arc::new(PolicySnapshot::new(
                Sessions::authorization_snapshot(
                    &self.inner.db,
                    self.inner.limits.max_policy_entries,
                    self.inner.limits.max_policy_bytes,
                )
                .await?,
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
        if *self.inner.policy_events.borrow() != next.revision {
            self.inner.policy_events.send_replace(next.revision);
        }
        *current = Some(Arc::clone(&next));
        Ok(next)
    }

    fn session_limits(&self) -> SessionLimits {
        SessionLimits {
            max_sessions: self.inner.limits.max_sessions,
            max_sessions_per_user: self.inner.limits.max_sessions_per_user,
            max_lifetime_seconds: self.inner.jwt.ttl_seconds,
        }
    }

    async fn login_inner(
        &self,
        request: LoginRequest,
        deadline: Instant,
    ) -> Result<LoginResponse, AuthError> {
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
        let credential = Sessions::credential(&self.inner.db, &username).await?;
        let keys = self.inner.keys.get().ok_or_else(unavailable)?;
        let hash = credential.as_ref().map_or_else(
            || keys.dummy_hash.clone(),
            |value| value.password_hash.clone(),
        );
        let demonstration = matches!(password.as_str(), "system_admin" | "admin" | "password");
        let verified = self.verify_password(password, hash, deadline).await?;
        let credential = credential
            .filter(|_| verified && !demonstration)
            .ok_or(AuthError::InvalidCredentials)?;
        let now = Utc::now().timestamp();
        let expires_at = now
            .checked_add(self.inner.jwt.ttl_seconds)
            .ok_or(AuthError::InvalidRequest)?;
        let session = Sessions::issue(
            &self.inner.db,
            SessionRegistration {
                session_id: Uuid::new_v4(),
                request_id: request.request_id,
                user_id: credential.user_id,
                verified_password_hash: credential.password_hash,
                now,
                expires_at,
            },
            &self.session_limits(),
        )
        .await?;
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
        Ok(LoginResponse {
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
    async fn login(&self, request: LoginRequest) -> Result<LoginResponse, AuthError> {
        self.inner
            .login_admission
            .lock()
            .map_err(|_| unavailable())?
            .admit(
                request
                    .username
                    .as_deref()
                    .ok_or(AuthError::InvalidRequest)?,
                &self.inner.limits,
                Instant::now(),
            )?;
        let service = self.clone();
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(self.inner.limits.request_timeout_ms))
            .ok_or(AuthError::InvalidRequest)?;
        self.owned(async move { service.login_inner(request, deadline).await })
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
        let session = Sessions::validate(
            &self.inner.db,
            id,
            user_id,
            claims.exp,
            Utc::now().timestamp(),
        )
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
            let result =
                Sessions::revoke(&service.inner.db, id, user_id, Utc::now().timestamp()).await;
            if let Some(lease) = service
                .inner
                .sessions
                .lock()
                .map_err(|_| unavailable())?
                .remove(&id)
                .and_then(|lease| lease.upgrade())
            {
                lease.cancellation.cancel();
            }
            drop(session_guard);
            result
        })
        .await
    }

    async fn change_password(
        &self,
        principal: &AuthenticatedPrincipal,
        old_password: String,
        new_password: String,
    ) -> Result<(), AuthError> {
        let claims = &principal.claims;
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
            return Err(AuthError::InvalidRequest);
        }
        let user_id = principal_id(claims)?;
        let generation = principal.credential_generation;
        let principal_copy = principal.clone();
        let username = claims.username.clone();
        let service = self.clone();
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(self.inner.limits.request_timeout_ms))
            .ok_or(AuthError::InvalidRequest)?;
        self.owned(async move {
            let credential = Sessions::credential(&service.inner.db, &username).await?.filter(|credential| credential.user_id == user_id && credential.generation == generation).ok_or(AuthError::InvalidSession)?;
            if !service.verify_password(old_password, credential.password_hash.clone(), deadline).await? { return Err(AuthError::InvalidCredentials); }
            let hash = service.hash_password(new_password, deadline).await?;
            let session_guard = service.inner.session_gate.lock().await;
            let session_id = Uuid::parse_str(&principal_copy.claims.jti).map_err(|_| AuthError::InvalidSession)?;
            Sessions::validate(&service.inner.db, session_id, user_id, principal_copy.claims.exp, Utc::now().timestamp()).await?.ok_or(AuthError::InvalidSession)?;
            let result = Sessions::change_password(&service.inner.db, user_id, &credential.password_hash, &hash, generation).await;
            let refreshed = service.refresh_live().await;
            result?; refreshed?;
            if user_id == 1 {
                match tokio::fs::remove_file(&service.inner.bootstrap_file).await {
                    Ok(()) => {}, Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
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
        mut mutation: IdentityMutation,
    ) -> Result<(), AuthError> {
        let service = self.clone();
        let principal = principal.clone();
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(self.inner.limits.request_timeout_ms))
            .ok_or(AuthError::InvalidRequest)?;
        self.owned(async move {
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
            service.prepare_mutation(&mut mutation, deadline).await?;
            let session_guard =
                tokio::time::timeout_at(deadline.into(), service.inner.session_gate.lock())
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
            let result = AuthIdentityRepository::apply(
                &service.inner.db,
                &principal,
                decision.policy_revision,
                mutation,
                service.inner.limits.max_policy_entries,
                service.inner.limits.max_policy_bytes,
            )
            .await;
            // Even an uncertain commit cannot leave live authority based on an old snapshot.
            let refreshed = service.refresh_live().await;
            result?;
            drop(session_guard);
            refreshed
        })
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

    async fn session_lease(
        &self,
        principal: &AuthenticatedPrincipal,
    ) -> Result<Arc<AuthenticatedSessionLease>, AuthError> {
        let claims = &principal.claims;
        let id = Uuid::parse_str(&claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let user_id = principal_id(claims)?;
        let session_guard = self.inner.session_gate.lock().await;
        let current = Sessions::validate(
            &self.inner.db,
            id,
            user_id,
            claims.exp,
            Utc::now().timestamp(),
        )
        .await?
        .ok_or(AuthError::InvalidSession)?;
        if current.credential_generation != principal.credential_generation
            || current.bootstrap_required != principal.bootstrap_required
        {
            return Err(AuthError::InvalidSession);
        }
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
            return Err(AuthError::Capacity);
        }
        let lease = Arc::new(AuthenticatedSessionLease {
            principal: principal.clone(),
            cancellation: CancellationToken::new(),
        });
        sessions.insert(id, Arc::downgrade(&lease));
        drop(sessions);
        drop(session_guard);
        Ok(lease)
    }

    async fn control_lease(
        &self,
        principal: &AuthenticatedPrincipal,
        permission: Permission,
    ) -> Result<Arc<ControlAuthorizationLease>, AuthError> {
        // The gate also orders credential mutations against lease registration.
        let session_guard = self.inner.session_gate.lock().await;
        let id = Uuid::parse_str(&principal.claims.jti).map_err(|_| AuthError::InvalidSession)?;
        let session = Sessions::validate(
            &self.inner.db,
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
        if controls.len() >= self.inner.max_control_leases {
            return Err(AuthError::Capacity);
        }
        let lease = Arc::new(ControlAuthorizationLease {
            user_id: principal.user_id,
            credential_generation: principal.credential_generation,
            permission,
            cancellation: CancellationToken::new(),
        });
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

    fn policy_events(&self) -> watch::Receiver<i64> {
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

fn unavailable() -> AuthError {
    AuthError::Unavailable("authentication owner is unavailable".into())
}
