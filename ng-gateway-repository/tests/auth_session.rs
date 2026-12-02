//! Authentication uses real SQLite authority, including login races and revocation.

use chrono::Utc;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, IdentityMutation},
    domain::{
        auth::Claims,
        auth_session::{AuthenticatedSession, SessionIssue, SessionLimits, SessionRegistration},
        role::NewRole,
    },
    enums::role::RoleType,
    error::auth::AuthError,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, RuntimeErr, Statement,
};
use std::error::Error;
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

fn limits() -> SessionLimits {
    SessionLimits {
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
    let first = created(store.issue(registration(request), &limits()).await?)?;
    let SessionIssue::Replayed(repeated) = store.issue(registration(request), &limits()).await?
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
    let first = created(store.issue(registration(Uuid::new_v4()), &limits()).await?)?;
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
        .issue(registration(Uuid::new_v4()), &limits())
        .await
        .is_err());
    let mut next = registration(Uuid::new_v4());
    next.verified_password_hash = "new-hash".into();
    let next = created(store.issue(next, &limits()).await?)?;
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
    let first = created(store.issue(registration(Uuid::new_v4()), &limits()).await?)?;
    created(store.issue(registration(Uuid::new_v4()), &limits()).await?)?;
    assert!(matches!(
        store.issue(registration(Uuid::new_v4()), &limits()).await?,
        SessionIssue::UserLimit
    ));
    let mut next = registration(Uuid::new_v4());
    next.now = 1601;
    next.expires_at = 1900;
    created(store.issue(next, &limits()).await?)?;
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
        .change_password(1, "verified-hash", "current-fixture-hash", 1)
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
                &limits(),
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
    let mutation = || {
        IdentityMutation::CreateRole(NewRole {
            name: "Rollback fixture".into(),
            code: "AUTH_SCOPE_FIXTURE".into(),
            sort: None,
            r#type: RoleType::Custom,
            additional_info: None,
        })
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
            .apply_identity(&principal, revision, mutation(), 1, 1 << 20)
            .await,
        Err(AuthError::Capacity)
    ));
    assert!(!present().await?);
    assert_eq!(store.policy_revision().await?, revision);

    db.execute_unprepared(
        "CREATE TEMP TRIGGER auth_fixture_reject BEFORE INSERT ON role
         WHEN NEW.code='AUTH_SCOPE_FIXTURE'
         BEGIN SELECT RAISE(ABORT,'authentication store fixture'); END",
    )
    .await?;
    let failure = store
        .apply_identity(&principal, revision, mutation(), 1024, 1 << 20)
        .await;
    assert!(
        matches!(
            failure,
            Err(AuthError::Storage(ref cause))
                if matches!(cause.downcast_ref::<DbErr>(),
                    Some(DbErr::Exec(RuntimeErr::SqlxError(source)) | DbErr::Query(RuntimeErr::SqlxError(source)))
                    if matches!(source.as_ref(), sqlx::Error::Database(error)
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
        .apply_identity(&principal, revision, mutation(), 1024, 1 << 20)
        .await?;
    assert!(present().await?);
    assert!(store.policy_revision().await? > revision);
    repository.close().await?;
    Ok(())
}
