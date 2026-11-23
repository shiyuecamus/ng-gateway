//! Authentication uses real SQLite authority, including login races and revocation.

use ng_gateway_models::domain::auth_session::{
    AuthenticatedSession, SessionIssue, SessionLimits, SessionRegistration,
};
use ng_gateway_repository::auth_session::AuthSessionRepository as Sessions;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};
use std::error::Error;
use uuid::Uuid;

async fn fixture() -> Result<DatabaseConnection, Box<dyn Error>> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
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
    Ok(db)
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
    let db = fixture().await?;
    let request = Uuid::new_v4();
    let first = created(Sessions::issue(&db, registration(request), &limits()).await?)?;
    let SessionIssue::Replayed(repeated) =
        Sessions::issue(&db, registration(request), &limits()).await?
    else {
        return Err("expected the original durable session on retry".into());
    };
    assert_eq!(first.session_id, repeated.session_id);
    assert!(Sessions::validate(&db, first.session_id, 1, 1600, 1001)
        .await?
        .is_some());
    assert!(Sessions::validate(&db, first.session_id, 2, 1600, 1001)
        .await?
        .is_none());
    assert!(Sessions::validate(&db, first.session_id, 1, 1700, 1001)
        .await?
        .is_none());
    Sessions::revoke(&db, first.session_id, 1, 1002).await?;
    assert!(
        Sessions::validate(&db.clone(), first.session_id, 1, 1600, 1003)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn password_changes_revoke_sessions_and_defeat_an_inflight_old_password_check(
) -> Result<(), Box<dyn Error>> {
    let db = fixture().await?;
    let first = created(Sessions::issue(&db, registration(Uuid::new_v4()), &limits()).await?)?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE user SET password='new-hash' WHERE id=1",
    ))
    .await?;
    assert!(Sessions::validate(&db, first.session_id, 1, 1600, 1001)
        .await?
        .is_none());
    assert!(
        Sessions::issue(&db, registration(Uuid::new_v4()), &limits())
            .await
            .is_err()
    );
    let mut next = registration(Uuid::new_v4());
    next.verified_password_hash = "new-hash".into();
    let next = created(Sessions::issue(&db, next, &limits()).await?)?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE user SET status=1 WHERE id=1",
    ))
    .await?;
    assert!(Sessions::validate(&db, next.session_id, 1, 1600, 1001)
        .await?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn authorization_changes_advance_the_durable_policy_revision() -> Result<(), Box<dyn Error>> {
    let db = fixture().await?;
    let mut revision = Sessions::policy_revision(&db).await?;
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
        let next = Sessions::policy_revision(&db).await?;
        assert!(next > revision);
        revision = next;
    }
    Ok(())
}

#[tokio::test]
async fn expired_sessions_free_capacity_without_accepting_their_tokens(
) -> Result<(), Box<dyn Error>> {
    let db = fixture().await?;
    let first = created(Sessions::issue(&db, registration(Uuid::new_v4()), &limits()).await?)?;
    created(Sessions::issue(&db, registration(Uuid::new_v4()), &limits()).await?)?;
    assert!(matches!(
        Sessions::issue(&db, registration(Uuid::new_v4()), &limits()).await?,
        SessionIssue::UserLimit
    ));
    let mut next = registration(Uuid::new_v4());
    next.now = 1601;
    next.expires_at = 1900;
    created(Sessions::issue(&db, next, &limits()).await?)?;
    assert!(Sessions::validate(&db, first.session_id, 1, 1600, 1601)
        .await?
        .is_none());
    Ok(())
}
