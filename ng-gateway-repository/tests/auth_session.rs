//! Authentication uses real SQLite authority, including login races and revocation.

use chrono::Utc;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, IdentityMutation},
    domain::{
        auth::Claims,
        auth_session::{
            AuthenticatedSession, AuthenticationWriteLimits, SessionIssue, SessionRegistration,
        },
        role::NewRole,
    },
    enums::role::RoleType,
    error::{auth::AuthError, storage::WriterError},
    settings::{RuntimeSettings, Sqlite, SqliteWriterSettings},
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, RuntimeErr, Statement,
};
use sqlx::Error as SqlxError;
use std::{error::Error, time::Instant};
use uuid::Uuid;

async fn fixture() -> Result<(InstalledSqlite, SqliteRepository, DatabaseConnection), Box<dyn Error>>
{
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE user SET password='verified-hash' WHERE id=1",
    ))
    .await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE auth_user_state SET generation=1 WHERE user_id=1",
    ))
    .await?;
    Ok((installed, repository, db))
}

fn registration(request_id: Uuid) -> SessionRegistration {
    SessionRegistration {
        session_id: Uuid::new_v4(),
        request_id,
        user_id: 1,
        verified_password_hash: "verified-hash".into(),
        now: 1000,
        expires_at: 1600,
    }
}

/// Only a committed new session may supply a native test identity.
fn created(issue: SessionIssue) -> Result<AuthenticatedSession, Box<dyn Error>> {
    match issue {
        SessionIssue::Created { session, .. } => Ok(session),
        _ => Err("expected a newly committed session".into()),
    }
}

fn limits() -> AuthenticationWriteLimits {
    AuthenticationWriteLimits {
        deadline: None,
        max_policy_entries: 1024,
        max_policy_bytes: 1 << 20,
        max_sessions: 4,
        max_sessions_per_user: 2,
        max_lifetime_seconds: 3600,
    }
}

#[tokio::test]
async fn login_retry_keeps_one_session_and_logout_survives_new_readers(
) -> Result<(), Box<dyn Error>> {
    let (installed, repository, _) = fixture().await?;
    let store = repository.authentication_store();
    let request = Uuid::new_v4();
    let first = created(store.issue(registration(request), limits()).await?)?;
    let SessionIssue::Replayed(repeated) = store.issue(registration(request), limits()).await?
    else {
        return Err("expected the original durable session on retry".into());
    };
    assert_eq!(first.session_id, repeated.session_id);
    assert!(store
        .validate(first.session_id, 1, 1600, 1001)
        .await?
        .is_some());
    assert!(store
        .validate(first.session_id, 2, 1600, 1001)
        .await?
        .is_none());
    assert!(store
        .validate(first.session_id, 1, 1700, 1001)
        .await?
        .is_none());
    store.revoke(first.session_id, 1, 1002).await?;
    repository.close().await?;
    let reopened = installed.open_repository().await?;
    assert!(reopened
        .authentication_store()
        .validate(first.session_id, 1, 1600, 1003)
        .await?
        .is_none());
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn password_changes_revoke_sessions_and_defeat_an_inflight_old_password_check(
) -> Result<(), Box<dyn Error>> {
    let (_installed, repository, db) = fixture().await?;
    let store = repository.authentication_store();
    let first = created(store.issue(registration(Uuid::new_v4()), limits()).await?)?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE user SET password='new-hash' WHERE id=1",
    ))
    .await?;
    assert!(store
        .validate(first.session_id, 1, 1600, 1001)
        .await?
        .is_none());
    assert!(store
        .issue(registration(Uuid::new_v4()), limits())
        .await
        .is_err());
    let mut next = registration(Uuid::new_v4());
    next.verified_password_hash = "new-hash".into();
    let next = created(store.issue(next, limits()).await?)?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE user SET status=1 WHERE id=1",
    ))
    .await?;
    assert!(store
        .validate(next.session_id, 1, 1600, 1001)
        .await?
        .is_none());
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn authorization_changes_advance_the_durable_policy_revision() -> Result<(), Box<dyn Error>> {
    let (_installed, repository, db) = fixture().await?;
    let store = repository.authentication_store();
    let mut revision = store.policy_revision().await?;
    for sql in [
        "INSERT INTO role(id,name,code,status) VALUES(2,'Operator','OPERATOR',0)",
        "INSERT INTO relation(from_id,from_type,to_id,to_type,type) VALUES(1,'USER',2,'ROLE','contains')",
        "INSERT INTO casbin(ptype,v0,v1,v2,v3) VALUES('p','OPERATOR','monitor:read','access','scope')",
        "UPDATE role SET status=1 WHERE id=2",
        "DELETE FROM relation WHERE to_id=2 AND to_type='ROLE'",
        "DELETE FROM casbin WHERE v0='OPERATOR'",
    ] {
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;
        let next = store.policy_revision().await?;
        assert!(next > revision);
        revision = next;
    }
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn expired_sessions_free_capacity_without_accepting_their_tokens(
) -> Result<(), Box<dyn Error>> {
    let (_installed, repository, _) = fixture().await?;
    let store = repository.authentication_store();
    let first = created(store.issue(registration(Uuid::new_v4()), limits()).await?)?;
    created(store.issue(registration(Uuid::new_v4()), limits()).await?)?;
    assert!(matches!(
        store.issue(registration(Uuid::new_v4()), limits()).await?,
        SessionIssue::UserLimit
    ));
    let mut next = registration(Uuid::new_v4());
    next.now = 1601;
    next.expires_at = 1900;
    created(store.issue(next, limits()).await?)?;
    assert!(store
        .validate(first.session_id, 1, 1600, 1601)
        .await?
        .is_none());
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn identity_failures_roll_back() -> Result<(), Box<dyn Error>> {
    let (_installed, repository, db) = fixture().await?;
    let store = repository.authentication_store();
    let now = Utc::now().timestamp();
    store
        .change_password(
            1,
            "verified-hash".into(),
            "current-fixture-hash".into(),
            1,
            limits(),
        )
        .await?;
    let session = created(
        store
            .issue(
                SessionRegistration {
                    now,
                    expires_at: now + 600,
                    verified_password_hash: "current-fixture-hash".into(),
                    ..registration(Uuid::new_v4())
                },
                limits(),
            )
            .await?,
    )?;
    assert!(!session.bootstrap_required);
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
            nbf: session.created_at,
            iat: session.created_at,
            user_id: session.user_id.to_string(),
            username: session.username,
            access_token_expire: session.expires_at,
        },
    };
    let revision = store.policy_revision().await?;
    let budget = ByteBudget::try_new(4096)?;
    let receipt = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))?;
    let role_name = "Rollback fixture";
    let role_code = "AUTH_SCOPE_FIXTURE";
    receipt.grow(role_name.len() + role_code.len())?;
    let mutation = || {
        BackingOwner::new(
            IdentityMutation::CreateRole(NewRole {
                name: role_name.into(),
                code: role_code.into(),
                sort: None,
                r#type: RoleType::Custom,
                additional_info: None,
            }),
            receipt.clone(),
        )
    };
    let present = || async {
        let row = db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT EXISTS(SELECT 1 FROM role WHERE code='AUTH_SCOPE_FIXTURE') AS present",
            ))
            .await?
            .ok_or_else(|| DbErr::RecordNotFound("identity fixture role".into()))?;
        row.try_get::<bool>("", "present")
    };
    assert!(matches!(
        store
            .apply_identity(
                &principal,
                revision,
                mutation(),
                AuthenticationWriteLimits {
                    max_policy_entries: 1,
                    ..limits()
                }
            )
            .await,
        Err(AuthError::Capacity)
    ));
    assert!(!present().await?);
    assert_eq!(store.policy_revision().await?, revision);

    db.execute_unprepared(
        "CREATE TRIGGER auth_fixture_reject BEFORE INSERT ON role
         WHEN NEW.code='AUTH_SCOPE_FIXTURE'
         BEGIN SELECT RAISE(ABORT,'authentication store fixture'); END",
    )
    .await?;
    let failure = store
        .apply_identity(&principal, revision, mutation(), limits())
        .await;
    assert!(
        matches!(
            failure,
            Err(AuthError::Storage(ref cause))
                if matches!(cause.downcast_ref::<DbErr>(),
                    Some(DbErr::Exec(RuntimeErr::SqlxError(source)) | DbErr::Query(RuntimeErr::SqlxError(source)))
                    if matches!(source.as_ref(), SqlxError::Database(error)
                    if error.code().as_deref() == Some("1811")
                    && error.message() == "authentication store fixture"))
        ),
        "{failure:?}"
    );
    assert!(!present().await?);
    assert_eq!(store.policy_revision().await?, revision);

    db.execute_unprepared("DROP TRIGGER auth_fixture_reject")
        .await?;
    store
        .apply_identity(&principal, revision, mutation(), limits())
        .await?;
    assert!(present().await?);
    assert!(store.policy_revision().await? > revision);
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn key_rotation_retires_retained_sessions_after_the_configured_limit_drops(
) -> Result<(), Box<dyn Error>> {
    let (_installed, repository, _) = fixture().await?;
    let store = repository.authentication_store();
    store
        .bind_signing_identity("1".repeat(64), limits())
        .await?;
    let first = created(store.issue(registration(Uuid::new_v4()), limits()).await?)?;
    created(store.issue(registration(Uuid::new_v4()), limits()).await?)?;
    let lower = AuthenticationWriteLimits {
        max_sessions: 1,
        max_sessions_per_user: 1,
        ..limits()
    };
    let expired = AuthenticationWriteLimits {
        deadline: Some(Instant::now()),
        ..lower
    };
    assert!(matches!(
        store.bind_signing_identity("2".repeat(64), expired).await,
        Err(AuthError::Writer(WriterError::Expired))
    ));
    assert!(store
        .validate(first.session_id, 1, first.expires_at, 1002)
        .await?
        .is_some());
    store.bind_signing_identity("2".repeat(64), lower).await?;
    assert_eq!(store.active_session_count(1002).await?, 0);
    assert!(store
        .validate(first.session_id, 1, first.expires_at, 1002)
        .await?
        .is_none());
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn unchanged_signing_key_reopens_when_the_writer_cannot_rotate_all_sessions(
) -> Result<(), Box<dyn Error>> {
    let (installed, repository, fixture_db) = fixture().await?;
    let store = repository.authentication_store();
    store
        .bind_signing_identity("1".repeat(64), limits())
        .await?;
    let first = created(store.issue(registration(Uuid::new_v4()), limits()).await?)?;
    created(store.issue(registration(Uuid::new_v4()), limits()).await?)?;
    drop(store);
    repository.close().await?;
    fixture_db.close().await?;
    // Only four ordinary work units are available. Rotation must scan and revoke two sessions.
    let config = Sqlite {
        path: installed.path().to_path_buf(),
        writer: SqliteWriterSettings {
            max_work: 8,
            completion_work: 4,
            recovery_batch: 1,
            ..SqliteWriterSettings::default()
        },
        ..Sqlite::default()
    };
    let original = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
    let (reopened, _) =
        InstalledSqlite::open_with_pool(&config, original, [0x41; 32].into()).await?;
    let store = reopened.authentication_store();
    store
        .bind_signing_identity("1".repeat(64), limits())
        .await?;
    assert!(matches!(
        store.bind_signing_identity("2".repeat(64), limits()).await,
        Err(AuthError::Writer(WriterError::TooLarge))
    ));
    assert_eq!(store.active_session_count(1002).await?, 2);
    assert!(store
        .validate(first.session_id, 1, first.expires_at, 1002)
        .await?
        .is_some());
    drop(store);
    reopened.close().await?;
    Ok(())
}
