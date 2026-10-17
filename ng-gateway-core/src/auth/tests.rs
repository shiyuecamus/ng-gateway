//! Real files, SQLite and signed tokens exercise one authority across its lifetimes.
use super::*;
use ng_gateway_models::constants::SYSTEM_ADMIN_ROLE_CODE;
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement};
use std::error::Error;
use tempfile::TempDir;

pub(crate) struct Fixture {
    directory: TempDir,
    settings: Settings,
    pub(crate) db: DatabaseConnection,
    pub(crate) service: Arc<AuthenticationService>,
}
impl Fixture {
    pub(crate) async fn new() -> Result<Self, Box<dyn Error>> {
        let directory = TempDir::new()?;
        let path = directory.path().join("authority.db");
        let config = directory.path().join("gateway.toml");
        std::fs::write(&config, format!("[db.sqlite]\npath = {:?}\n[web.authentication]\nrequest_timeout_ms = 15000\nlogin_account_burst = 32\n", path.to_string_lossy()))?;
        let settings = Settings::new(config.to_string_lossy().into_owned())?;
        let mut options = ConnectOptions::new(format!("sqlite:{}?mode=rwc", path.display()));
        options.max_connections(1).sqlx_logging(false);
        let db = Database::connect(options).await?;
        ng_gateway_storage::boot::initialize(&db).await?;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE user SET username='operator',password=? WHERE id=1",
            [bcrypt::hash("system_admin", 4)?.into()],
        ))
        .await?;
        let service = AuthenticationService::new(db.clone(), &settings, Handle::current()).await?;
        Ok(Self {
            directory,
            settings,
            db,
            service,
        })
    }
    fn bootstrap_password(&self) -> Result<String, Box<dyn Error>> {
        if !self.directory.path().join("authority.db").is_file() {
            return Err("authentication fixture database disappeared".into());
        }
        let body: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&self.service.inner.bootstrap_file)?)?;
        Ok(body["password"]
            .as_str()
            .ok_or("missing bootstrap password")?
            .into())
    }
    async fn login(&self, password: &str) -> Result<LoginResponse, AuthError> {
        self.service
            .login(LoginRequest {
                request_id: Uuid::new_v4(),
                username: Some("operator".into()),
                password: Some(password.into()),
            })
            .await
    }
    pub(crate) async fn ready(&self) -> Result<AuthenticatedPrincipal, Box<dyn Error>> {
        let password = self.bootstrap_password()?;
        let response = self.login(&password).await?;
        assert!(response.must_change_password);
        let principal = self.service.authenticate(&response.token).await?;
        self.service
            .change_password(&principal, password, "Changed private password 456".into())
            .await?;
        assert!(self.service.authenticate(&response.token).await.is_err());
        let response = self.login("Changed private password 456").await?;
        assert!(!response.must_change_password);
        assert!(self.service.control_ready());
        Ok(self.service.authenticate(&response.token).await?)
    }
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
        fixture.login("system_admin").await,
        Err(AuthError::InvalidCredentials)
    ));
    let principal = fixture.ready().await?;
    let stream = fixture.service.session_lease(&principal).await?;
    let control = fixture
        .service
        .control_lease(&principal, admin_permission())
        .await?;
    fixture.service.logout(&principal).await?;
    assert!(stream.cancellation.is_cancelled());
    assert!(!control.cancellation.is_cancelled());
    fixture.service.dispatch_authorization(&control).await?;
    assert!(fixture.service.session_lease(&principal).await.is_err());
    fixture
        .db
        .execute(Statement::from_string(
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
    fixture.db.close().await?;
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
        .control_lease(&principal, admin_permission())
        .await?;
    fixture
        .service
        .change_password(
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
    fixture.db.close().await?;
    Ok(())
}

#[tokio::test]
async fn database_failure_cancels_every_live_lease_and_recovery_does_not_resurrect_them(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let principal = fixture.ready().await?;
    let a = fixture.service.session_lease(&principal).await?;
    let second = fixture.login("Changed private password 456").await?;
    let principal2 = fixture.service.authenticate(&second.token).await?;
    let b = fixture.service.session_lease(&principal2).await?;
    let control = fixture
        .service
        .control_lease(&principal, admin_permission())
        .await?;
    fixture
        .db
        .execute(Statement::from_string(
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
        .execute(Statement::from_string(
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
    fixture.db.close().await?;
    Ok(())
}

#[tokio::test]
async fn revoked_signed_session_stays_revoked_after_database_and_authority_reopen(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    fixture.ready().await?;
    let login = fixture.login("Changed private password 456").await?;
    let principal = fixture.service.authenticate(&login.token).await?;
    fixture.service.logout(&principal).await?;
    fixture.service.stop().await?;
    fixture.db.close().await?;
    drop(fixture.service);
    let db = Database::connect(fixture.settings.db.sqlite.to_url()).await?;
    let next = AuthenticationService::new(db.clone(), &fixture.settings, Handle::current()).await?;
    assert!(matches!(
        next.authenticate(&login.token).await,
        Err(AuthError::InvalidSession)
    ));
    next.stop().await?;
    db.close().await?;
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
    tokio::task::yield_now().await;
    assert!(!stopping.is_finished());
    release
        .send(())
        .map_err(|_| "admitted operation was abandoned")?;
    stopping.await??;
    fixture.db.close().await?;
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
    fixture.db.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_second_gateway_cannot_share_installation_authority_while_the_first_owner_is_alive(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    assert!(matches!(
        AuthenticationService::new(fixture.db.clone(), &fixture.settings, Handle::current()).await,
        Err(AuthError::Unavailable(_))
    ));
    fixture.service.stop().await?;
    // Authentication stops before native completion; the installation lock still protects it.
    assert!(
        AuthenticationService::new(fixture.db.clone(), &fixture.settings, Handle::current())
            .await
            .is_err()
    );
    drop(fixture.service);
    let next = AuthenticationService::new(fixture.db.clone(), &fixture.settings, Handle::current())
        .await?;
    next.stop().await?;
    fixture.db.close().await?;
    Ok(())
}
