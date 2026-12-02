//! Real SQLite CAS, constraint and transaction tests using the boot schema.

use crate::{
    channel_configuration::{ChannelConfigurationRepository as Repository, ConfigurationError},
    persistence::configuration_state::ConfigurationState,
};
use ng_gateway_domain::domain::configuration::ConfigurationView;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, DbErr,
    Statement, TransactionTrait,
};

async fn database() -> Result<(InstalledSqlite, DatabaseConnection), Box<dyn std::error::Error>> {
    let installed = InstalledSqlite::new().await?;
    let mut options = ConnectOptions::new(installed.url());
    options.max_connections(1);
    let db = Database::connect(options).await?;
    execute(&db, "PRAGMA foreign_keys = ON").await?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(), ng_gateway_sdk::sdk::SDK_VERSION.into(), "a".repeat(64).into()],
    )).await?;
    execute(&db, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{\"phase\":\"before\"}')").await?;
    crate::channel_configuration::ChannelConfigurationRepository::insert_initial(&db, 1).await?;
    Ok((installed, db))
}

async fn execute<C: ConnectionTrait>(db: &C, sql: &str) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        sql.to_owned(),
    ))
    .await?;
    Ok(())
}

#[tokio::test]
async fn repeated_advance_and_late_finish_cannot_overwrite_a_new_desire(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_installed, db) = database().await?;
    let initial = Repository::get(&db, 1)
        .await?
        .ok_or("missing initial configuration")?;
    assert_eq!(initial.state, ConfigurationState::Pending);
    assert_eq!(initial.applied_revision, None);
    assert!(matches!(
        Repository::mark_active(&db, 1, 1).await,
        Err(ConfigurationError::InvalidTransition { .. })
    ));
    Repository::mark_activating(&db, 1, 1).await?;
    Repository::mark_active(&db, 1, 1).await?;
    let second = Repository::advance(&db, 1, 1).await?;
    assert_eq!(second.desired_revision_value()?, 2);
    assert_eq!(second.applied_revision, Some(1));
    assert_eq!(second.state, ConfigurationState::Pending);
    assert!(matches!(
        Repository::advance(&db, 1, 1).await,
        Err(ConfigurationError::Conflict {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    Repository::mark_activating(&db, 1, 2).await?;
    let third = Repository::advance(&db, 1, 2).await?;
    assert_eq!(third.desired_revision_value()?, 3);
    for result in [
        Repository::mark_active(&db, 1, 2).await,
        Repository::mark_disabled(&db, 1, 2).await,
        Repository::mark_failed(&db, 1, 2, "late failure").await,
    ] {
        assert!(matches!(
            result,
            Err(ConfigurationError::Conflict {
                expected: 2,
                actual: 3,
                ..
            })
        ));
    }
    let final_state = Repository::get(&db, 1).await?.ok_or("missing final row")?;
    assert_eq!(final_state.state, ConfigurationState::Pending);
    assert_eq!(final_state.applied_revision, Some(1));
    assert_eq!(final_state.last_error, None);
    Ok(())
}

#[tokio::test]
async fn concurrent_cas_advances_only_once() -> Result<(), Box<dyn std::error::Error>> {
    let (_installed, db) = database().await?;
    let (first, second) = tokio::join!(
        Repository::advance(&db, 1, 1),
        Repository::advance(&db, 1, 1)
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let loser = if first.is_err() { first } else { second };
    assert!(matches!(
        loser,
        Err(ConfigurationError::Conflict {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    assert_eq!(
        Repository::get(&db, 1)
            .await?
            .ok_or("missing row")?
            .desired_revision_value()?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn desired_mutation_and_revision_roll_back_in_the_same_transaction(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_installed, db) = database().await?;
    let transaction = db.begin().await?;
    execute(
        &transaction,
        "UPDATE channel SET driver_config='{\"phase\":\"after\"}' WHERE id=1",
    )
    .await?;
    Repository::advance(&transaction, 1, 1).await?;
    execute(&transaction, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(2,1,'fixture-2','{}','{}')").await?;
    Repository::insert_initial(&transaction, 2).await?;
    transaction.rollback().await?;
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT driver_config FROM channel WHERE id=1",
        ))
        .await?
        .ok_or("missing channel")?;
    assert_eq!(
        row.try_get::<String>("", "driver_config")?,
        "{\"phase\":\"before\"}"
    );
    assert_eq!(
        Repository::get(&db, 1)
            .await?
            .ok_or("missing revision")?
            .desired_revision_value()?,
        1
    );
    assert!(Repository::get(&db, 2).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn database_constraints_reject_impossible_states_and_preserve_valid_state(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_installed, db) = database().await?;
    for assignment in [
        "desired_revision=0",
        "desired_revision=-1",
        "desired_revision=1.5",
        "desired_revision=9223372036854775808",
        "applied_revision=0",
        "applied_revision=2",
        "state='unknown'",
        "state='active'",
        "state='disabled'",
        "state='failed'",
        "state='failed',last_error='   '",
        "last_error='unexpected diagnostic'",
        "updated_at='invalid time'",
    ] {
        let sql = format!("UPDATE channel_configuration SET {assignment} WHERE channel_id=1");
        assert!(
            execute(&db, &sql).await.is_err(),
            "accepted invalid state: {assignment}"
        );
    }
    assert!(matches!(
        Repository::mark_failed(&db, 1, 1, "  ").await,
        Err(ConfigurationError::InvalidDiagnostic)
    ));
    assert!(matches!(
        Repository::mark_failed(&db, 1, 1, &"x".repeat(4097)).await,
        Err(ConfigurationError::InvalidDiagnostic)
    ));
    let state = Repository::get(&db, 1).await?.ok_or("missing row")?;
    assert_eq!(state.state, ConfigurationState::Pending);
    assert_eq!(state.applied_revision, None);
    Ok(())
}

#[tokio::test]
async fn failure_keeps_applied_history_and_disabled_applies_its_exact_revision(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_installed, db) = database().await?;
    Repository::mark_activating(&db, 1, 1).await?;
    Repository::mark_active(&db, 1, 1).await?;
    Repository::advance(&db, 1, 1).await?;
    let failed = Repository::mark_failed(&db, 1, 2, " invalid point address ").await?;
    assert_eq!(failed.applied_revision, Some(1));
    assert_eq!(failed.last_error.as_deref(), Some("invalid point address"));
    Repository::mark_activating(&db, 1, 2).await?;
    let disabled = Repository::mark_disabled(&db, 1, 2).await?;
    assert_eq!(disabled.applied_revision, Some(2));
    assert_eq!(disabled.state, ConfigurationState::Disabled);
    assert_eq!(disabled.last_error, None);
    assert!(matches!(
        Repository::mark_failed(&db, 1, 2, "late same-revision failure").await,
        Err(ConfigurationError::InvalidTransition { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn missing_rows_foreign_keys_and_revision_exhaustion_are_explicit(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_installed, db) = database().await?;
    assert!(Repository::get(&db, 999).await?.is_none());
    assert!(matches!(
        Repository::advance(&db, 999, 1).await,
        Err(ConfigurationError::Missing { channel_id: 999 })
    ));
    assert!(Repository::insert_initial(&db, 999).await.is_err());
    assert!(Repository::insert_initial(&db, 1).await.is_err());
    assert!(Repository::list(&db, &[]).await?.is_empty());
    assert_eq!(Repository::list(&db, &[1, 999]).await?.len(), 1);
    assert!(matches!(
        Repository::advance(&db, 1, 0).await,
        Err(ConfigurationError::InvalidRevision(0))
    ));
    assert!(matches!(
        Repository::advance(&db, 1, u64::MAX).await,
        Err(ConfigurationError::InvalidRevision(_))
    ));
    execute(
        &db,
        "UPDATE channel_configuration SET desired_revision=9223372036854775807 WHERE channel_id=1",
    )
    .await?;
    assert!(matches!(
        Repository::advance(&db, 1, i64::MAX as u64).await,
        Err(ConfigurationError::RevisionExhausted { channel_id: 1 })
    ));
    let maximal = Repository::get(&db, 1)
        .await?
        .ok_or("missing maximal row")?;
    assert_eq!(
        ConfigurationView::try_from(&maximal)?.desired_revision,
        "9223372036854775807"
    );
    execute(&db, "DELETE FROM channel WHERE id=1").await?;
    assert!(
        Repository::get(&db, 1).await?.is_none(),
        "channel deletion did not cascade"
    );
    Ok(())
}
