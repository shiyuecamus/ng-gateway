//! Real files, SQLite and signed tokens exercise one authority across its lifetimes.
use super::*;
use crate::{
    control::{admission::ControlAdmission, ControlCoordinator},
    request_input_fixture,
};
use ng_gateway_domain::{
    domain::auth_session::SessionIssue,
    domain::commissioning::Authority as EditAuthority,
    enums::common::{EntityType, Operation, Status},
    error::NGResult,
    lifecycle::installation::DatabaseOpen,
    ports::engineering_publication::{EngineeringAssetReader, EngineeringCaptureStore},
    rbac::SYSTEM_ADMIN_ROLE_CODE,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use serde_json::Value;
use std::{
    error::Error,
    fs,
    path::PathBuf,
    time::{Duration as TimeDuration, Instant as TimeInstant},
};
use tempfile::TempDir;
use tokio::{
    sync::{Barrier, Semaphore},
    task as tokio_task, time,
};

const AUTHORITY_DB: &str = "authority.db";

/// Issue a real session in the configuration fixture's database and evaluate its installed policy.
pub(crate) async fn configuration_authority(
    store: &dyn AuthenticationStore,
    status: Status,
) -> Result<EditAuthority, Box<dyn Error>> {
    let settings = Authentication::default();
    let limits = AuthenticationWriteLimits {
        deadline: None,
        max_policy_entries: settings.max_policy_entries,
        max_policy_bytes: settings.max_policy_bytes,
        max_sessions: settings.max_sessions,
        max_sessions_per_user: settings.max_sessions_per_user,
        max_lifetime_seconds: 3600,
    };
    let credential = store
        .bootstrap_credential()
        .await?
        .ok_or("missing seeded account")?;
    let hash = if credential.bootstrap_required {
        let hash = bcrypt::hash("Isolated configuration fixture credential", 4)?;
        store
            .change_password(
                credential.user_id,
                credential.password_hash,
                hash.clone(),
                credential.generation,
                limits,
            )
            .await?;
        hash
    } else {
        credential.password_hash
    };
    let now = Utc::now().timestamp();
    let request = SessionRegistration {
        session_id: Uuid::new_v4(),
        request_id: Uuid::new_v4(),
        user_id: credential.user_id,
        verified_password_hash: hash,
        now,
        expires_at: now + 3600,
    };
    let SessionIssue::Created { session, .. } = store.issue(request, limits).await? else {
        return Err("expected newly issued channel creation session".into());
    };
    let principal = AuthenticatedPrincipal {
        user_id: session.user_id,
        credential_generation: session.credential_generation,
        bootstrap_required: session.bootstrap_required,
        claims: Claims {
            jti: session.session_id.to_string(),
            sub: session.user_id.to_string(),
            iss: "fixture".into(),
            aud: None,
            exp: session.expires_at,
            nbf: now,
            iat: now,
            user_id: session.user_id.to_string(),
            username: session.username,
            access_token_expire: 3600,
        },
    };
    let policy = PolicySnapshot::new(
        store
            .authorization_snapshot(limits.max_policy_entries, limits.max_policy_bytes)
            .await?,
    )?;
    let create = Permission::operation(EntityType::Channel, Operation::Create, "channel:create");
    let required = if status == Status::Enabled {
        Permission::All(vec![
            create,
            Permission::operation(EntityType::Channel, Operation::Write, "channel:write"),
        ])
    } else {
        create
    };
    let decision = policy.authorize(
        principal.user_id,
        principal.credential_generation,
        &required,
    )?;
    if !decision.allowed
        || principal.bootstrap_required
        || decision.credential_generation != principal.credential_generation
    {
        return Err("unverified test principal".into());
    }
    Ok(EditAuthority {
        session: ng_gateway_domain::authentication::SessionProof::try_from(&principal)?,
        policy_revision: decision.policy_revision,
        deadline: None,
    })
}

pub(crate) struct Fixture {
    cpu: Arc<CpuPool>,
    directory: TempDir,
    settings: Settings,
    repository: Arc<SqliteRepository>,
    pub(crate) db: DatabaseConnection,
    #[cfg(target_os = "macos")]
    pub(crate) reader: DatabaseConnection,
    pub(crate) service: Arc<AuthenticationService>,
    pub(crate) original_runtime: ByteBudget,
}
impl Fixture {
    pub(crate) async fn new() -> Result<Self, Box<dyn Error>> {
        let root = ByteBudget::control_bytes().expect("test root layout");
        let original = ByteBudget::try_new(
            root.checked_add(16 * 1024 * 1024)
                .expect("test quota total"),
        )?;
        Self::with_original_runtime(original).await
    }

    pub(crate) async fn with_original_runtime(
        original_runtime: ByteBudget,
    ) -> Result<Self, Box<dyn Error>> {
        let directory = TempDir::new()?;
        let path = directory.path().join(AUTHORITY_DB);
        let config = directory.path().join("gateway.toml");
        fs::write(&config, format!("[db.sqlite]\npath = {:?}\nmax_read_connections = 1\n[web.authentication]\nrequest_timeout_ms = 15000\nlogin_account_burst = 32\n", path.to_string_lossy()))?;
        let settings = Settings::new(config.to_string_lossy().into_owned())?;
        let (repository, reader) = InstalledSqlite::open_with_reader_pool(
            &settings.db.sqlite,
            original_runtime.clone(),
            [0x41; 32].into(),
        )
        .await?;
        let db = InstalledSqlite::fixture_connection(&settings.db.sqlite).await?;
        #[cfg(not(target_os = "macos"))]
        drop(reader);
        let repository = Arc::new(repository);
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE user SET username='operator',password=? WHERE id=1",
            [bcrypt::hash("system_admin", 4)?.into()],
        ))
        .await?;
        let cpu = Arc::new(
            CpuPool::start(
                &Handle::current(),
                &original_runtime,
                settings.general.runtime.cpu_threads,
            )
            .await?,
        );
        let service = AuthenticationService::new(
            repository.authentication_store(),
            &settings,
            Handle::current(),
            original_runtime.clone(),
            Arc::clone(&cpu),
            TimeInstant::now() + TimeDuration::from_millis(settings.general.startup_timeout_ms),
        )
        .await?;
        Ok(Self {
            cpu,
            directory,
            settings,
            repository,
            db,
            #[cfg(target_os = "macos")]
            reader,
            service,
            original_runtime,
        })
    }
    /// Read the same physical asset catalog used by this fixture's capture store.
    pub(crate) fn asset_reader(&self) -> Arc<dyn EngineeringAssetReader> {
        self.repository.engineering_asset_reader()
    }

    /// Supply the capture store backed by the same physical pool as this authority.
    pub(crate) fn capture_store(&self) -> Arc<dyn EngineeringCaptureStore> {
        self.repository.engineering_capture_store()
    }

    /// Share the exact installation that owns the authority's physical pool.
    pub(crate) fn repository(&self) -> Arc<SqliteRepository> {
        Arc::clone(&self.repository)
    }

    /// Close this fixture's actual pool and join its installed native owner.
    pub(crate) async fn close_database(&self) -> NGResult<()> {
        self.repository.close().await
    }

    fn admit_control(&self) -> NGResult<ControlAdmission> {
        ControlCoordinator::new(
            self.repository.control_operations(),
            self.settings.general.control.clone(),
            self.original_runtime.clone(),
        )?
        .admit()
    }

    /// The original authority database shared by control and authentication fixtures.
    pub(crate) fn database_path(&self) -> PathBuf {
        self.directory.path().join(AUTHORITY_DB)
    }

    fn bootstrap_password(&self) -> Result<String, Box<dyn Error>> {
        if !self.database_path().is_file() {
            return Err("authentication fixture database disappeared".into());
        }
        let body: Value = serde_json::from_slice(&fs::read(&self.service.inner.bootstrap_file)?)?;
        Ok(body["password"]
            .as_str()
            .ok_or("missing bootstrap password")?
            .into())
    }
    async fn login_fixture(&self, password: &str) -> Result<LoginOutcome, AuthError> {
        self.service
            .login_fixture(LoginAttempt {
                request_id: Uuid::new_v4(),
                username: Some("operator".into()),
                password: Some(password.into()),
            })
            .await
    }
    pub(crate) async fn ready(&self) -> Result<AuthenticatedPrincipal, Box<dyn Error>> {
        let password = self.bootstrap_password()?;
        let response = self.login_fixture(&password).await?;
        assert!(response.must_change_password);
        let principal = self.service.authenticate(&response.token).await?;
        self.service
            .change_password_fixture(&principal, password, "Changed private password 456".into())
            .await?;
        assert!(self.service.authenticate(&response.token).await.is_err());
        let response = self.login_fixture("Changed private password 456").await?;
        assert!(!response.must_change_password);
        assert!(self.service.control_ready());
        Ok(self.service.authenticate(&response.token).await?)
    }
}

#[tokio::test]
async fn original_auth_slots_count_real_admission_and_timed_crypto_waits(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    fixture.ready().await?;
    let initial = fixture.service.quota_snapshot();
    assert_eq!(initial.requests.used.0, 0);
    assert!(initial.crypto.peak.0 >= 1);
    assert_eq!(initial.crypto.used.0, 0);

    let pending = fixture.settings.web.authentication.max_pending;
    let registered = Arc::new(Barrier::new(pending + 1));
    let release = Arc::new(Semaphore::new(0));
    let mut observers = Vec::with_capacity(pending);
    for _ in 0..pending {
        let service = Arc::clone(&fixture.service);
        let registered = Arc::clone(&registered);
        let release = Arc::clone(&release);
        observers.push(tokio::spawn(async move {
            service
                .owned(async move {
                    registered.wait().await;
                    let permit = release.acquire().await.map_err(|_| unavailable())?;
                    drop(permit);
                    Ok(())
                })
                .await
        }));
    }
    time::timeout(Duration::from_secs(5), registered.wait()).await?;
    assert!(matches!(
        fixture.service.owned(async { Ok(()) }).await,
        Err(AuthError::Capacity)
    ));
    let pressured = fixture.service.quota_snapshot();
    assert_eq!(
        (pressured.requests.used, pressured.requests.peak),
        (pressured.requests.limit, pressured.requests.limit)
    );
    assert_eq!(pressured.refused_requests.0, 1);
    release.add_permits(pending);
    for observer in observers {
        observer.await??;
    }
    assert_eq!(fixture.service.quota_snapshot().requests.used.0, 0);

    let mut native = Vec::new();
    for _ in 0..fixture.settings.web.authentication.max_crypto_workers {
        native.push(
            fixture
                .service
                .crypto_slot(Instant::now() + Duration::from_secs(1))
                .await?,
        );
    }
    let overloaded = fixture
        .service
        .crypto_slot(Instant::now() + Duration::from_millis(10))
        .await;
    assert!(matches!(overloaded, Err(AuthError::Capacity)));
    let actual = fixture.service.quota_snapshot();
    assert_eq!(
        (actual.crypto.used, actual.crypto.peak),
        (actual.crypto.limit, actual.crypto.limit)
    );
    assert_eq!(actual.refused_crypto_waits.0, 1);
    drop(native);
    assert_eq!(fixture.service.quota_snapshot().crypto.used.0, 0);
    fixture.service.stop().await?;
    fixture.close_database().await?;
    Ok(())
}

fn admin_permission() -> Permission {
    Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()])
}

#[tokio::test]
async fn bootstrap_logout_and_control_authority_have_distinct_lifetimes(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    assert!(!fixture.service.control_ready());
    assert!(matches!(
        fixture.login_fixture("system_admin").await,
        Err(AuthError::InvalidCredentials)
    ));
    let principal = fixture.ready().await?;
    let stream = fixture.service.session_lease(&principal).await?;
    let control = fixture
        .service
        .control_lease(
            &principal,
            admin_permission(),
            Box::new(fixture.admit_control()?),
        )
        .await?;
    fixture.service.logout(&principal).await?;
    assert!(stream.cancellation.is_cancelled());
    assert!(!control.cancellation.is_cancelled());
    fixture.service.dispatch_authorization(&control).await?;
    assert!(fixture.service.session_lease(&principal).await.is_err());
    fixture
        .db
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DELETE FROM relation WHERE id=1",
        ))
        .await?;
    fixture.service.refresh().await?;
    assert!(control.cancellation.is_cancelled());
    assert!(fixture
        .service
        .dispatch_authorization(&control)
        .await
        .is_err());
    fixture.service.stop().await?;
    fixture.close_database().await?;
    Ok(())
}

#[tokio::test]
async fn permission_removal_cancels_registered_control_and_password_change_cancels_all_sessions(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let principal = fixture.ready().await?;
    let lease = fixture.service.session_lease(&principal).await?;
    let control = fixture
        .service
        .control_lease(
            &principal,
            admin_permission(),
            Box::new(fixture.admit_control()?),
        )
        .await?;
    fixture
        .service
        .change_password_fixture(
            &principal,
            "Changed private password 456".into(),
            "Another private password 789".into(),
        )
        .await?;
    assert!(lease.cancellation.is_cancelled());
    assert!(control.cancellation.is_cancelled());
    assert!(fixture
        .service
        .dispatch_authorization(&control)
        .await
        .is_err());
    fixture.service.stop().await?;
    fixture.close_database().await?;
    Ok(())
}

#[tokio::test]
async fn database_failure_cancels_every_live_lease_and_recovery_does_not_resurrect_them(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let principal = fixture.ready().await?;
    let a = fixture.service.session_lease(&principal).await?;
    let second = fixture
        .login_fixture("Changed private password 456")
        .await?;
    let principal2 = fixture.service.authenticate(&second.token).await?;
    let b = fixture.service.session_lease(&principal2).await?;
    let control = fixture
        .service
        .control_lease(
            &principal,
            admin_permission(),
            Box::new(fixture.admit_control()?),
        )
        .await?;
    fixture
        .db
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "ALTER TABLE auth_policy_state RENAME TO faulted_policy_state",
        ))
        .await?;
    assert!(fixture.service.refresh().await.is_err());
    assert!(a.cancellation.is_cancelled() && b.cancellation.is_cancelled());
    assert!(control.cancellation.is_cancelled());
    assert!(!fixture.service.control_ready());
    fixture
        .db
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "ALTER TABLE faulted_policy_state RENAME TO auth_policy_state",
        ))
        .await?;
    fixture.service.refresh().await?;
    assert!(fixture.service.control_ready());
    let recovered = fixture.service.session_lease(&principal).await?;
    assert!(!recovered.cancellation.is_cancelled());
    assert!(!Arc::ptr_eq(&a, &recovered));
    assert!(control.cancellation.is_cancelled());
    fixture.service.stop().await?;
    fixture.close_database().await?;
    Ok(())
}

#[tokio::test]
async fn revoked_signed_session_stays_revoked_after_database_and_authority_reopen(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    fixture.ready().await?;
    let login = fixture
        .login_fixture("Changed private password 456")
        .await?;
    let principal = fixture.service.authenticate(&login.token).await?;
    fixture.service.logout(&principal).await?;
    fixture.service.stop().await?;
    fixture.close_database().await?;
    drop(fixture.service);
    let repository = SqliteRepository::open(
        &fixture.settings.db.sqlite,
        fixture.original_runtime.clone().into(),
        DatabaseOpen::Run([0x41; 32].into()),
    )
    .await?;
    let next = AuthenticationService::new(
        repository.authentication_store(),
        &fixture.settings,
        Handle::current(),
        fixture.original_runtime.clone(),
        Arc::clone(&fixture.cpu),
        TimeInstant::now() + TimeDuration::from_millis(fixture.settings.general.startup_timeout_ms),
    )
    .await?;
    assert!(matches!(
        next.authenticate(&login.token).await,
        Err(AuthError::InvalidSession)
    ));
    next.stop().await?;
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_request_cannot_abandon_an_admitted_mutation_during_shutdown(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let (entered, ready) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let service = Arc::clone(&fixture.service);
    let task = tokio::spawn(async move {
        service
            .owned(async move {
                let _ = entered.send(());
                released.await.map_err(|_| unavailable())?;
                Ok(())
            })
            .await
    });
    ready.await?;
    task.abort();
    let service = Arc::clone(&fixture.service);
    let stopping = tokio::spawn(async move { service.stop().await });
    tokio_task::yield_now().await;
    assert!(!stopping.is_finished());
    release
        .send(())
        .map_err(|_| "admitted operation was abandoned")?;
    stopping.await??;
    fixture.close_database().await?;
    Ok(())
}

#[tokio::test]
async fn valid_signature_cannot_replace_audience_session_identity_or_persisted_expiry(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let principal = fixture.ready().await?;
    let key = &fixture
        .service
        .inner
        .keys
        .get()
        .ok_or("keys are missing")?
        .encoding;
    for index in 0..4 {
        let mut claims = principal.claims.clone();
        match index {
            0 => claims.aud = None,
            1 => claims.iss = "another-installation".into(),
            2 => claims.exp += 1,
            _ => claims.jti = Uuid::new_v4().to_string(),
        }
        let token = jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, key)?;
        assert!(matches!(
            fixture.service.authenticate(&token).await,
            Err(AuthError::InvalidSession)
        ));
    }
    fixture.service.stop().await?;
    fixture.close_database().await?;
    Ok(())
}

#[tokio::test]
async fn a_second_gateway_cannot_share_installation_authority_while_the_first_owner_is_alive(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    assert!(matches!(
        AuthenticationService::new(
            fixture.repository.authentication_store(),
            &fixture.settings,
            Handle::current(),
            fixture.original_runtime.clone(),
            Arc::clone(&fixture.cpu),
            TimeInstant::now()
                + TimeDuration::from_millis(fixture.settings.general.startup_timeout_ms),
        )
        .await,
        Err(AuthError::Unavailable(_))
    ));
    fixture.service.stop().await?;
    // Authentication stops before native completion; the installation lock still protects it.
    assert!(AuthenticationService::new(
        fixture.repository.authentication_store(),
        &fixture.settings,
        Handle::current(),
        fixture.original_runtime.clone(),
        Arc::clone(&fixture.cpu),
        TimeInstant::now() + TimeDuration::from_millis(fixture.settings.general.startup_timeout_ms),
    )
    .await
    .is_err());
    drop(fixture.service);
    let next = AuthenticationService::new(
        fixture.repository.authentication_store(),
        &fixture.settings,
        Handle::current(),
        fixture.original_runtime.clone(),
        Arc::clone(&fixture.cpu),
        TimeInstant::now() + TimeDuration::from_millis(fixture.settings.general.startup_timeout_ms),
    )
    .await?;
    next.stop().await?;
    fixture.repository.close().await?;
    Ok(())
}

impl AuthenticationService {
    /// Exercise the production owned-input login through this fixture's original domain.
    pub(crate) async fn login_fixture(
        &self,
        request: LoginAttempt,
    ) -> Result<LoginOutcome, AuthError> {
        let input = request_input_fixture::input(&self.inner.original_runtime, || request)
            .map_err(|_| AuthError::Capacity)?;
        AuthenticationAuthority::login(self, input)
            .await
            .into_parts()
            .value
    }
    /// Exercise the production identity mutation receiver with retained fixture input.
    pub(crate) async fn mutate_fixture(
        &self,
        principal: &AuthenticatedPrincipal,
        mutation: IdentityMutation,
    ) -> Result<(), AuthError> {
        let input = request_input_fixture::input(&self.inner.original_runtime, || mutation)
            .map_err(|_| AuthError::Capacity)?;
        AuthenticationAuthority::mutate(self, principal, input)
            .await
            .into_parts()
            .value
    }
    /// Exercise password verification and hashing under the actual owned-input receiver.
    pub(crate) async fn change_password_fixture(
        &self,
        principal: &AuthenticatedPrincipal,
        old: String,
        new: String,
    ) -> Result<(), AuthError> {
        let input = request_input_fixture::input(&self.inner.original_runtime, || (old, new))
            .map_err(|_| AuthError::Capacity)?;
        AuthenticationAuthority::change_password(self, principal, input)
            .await
            .into_parts()
            .value
    }
}
