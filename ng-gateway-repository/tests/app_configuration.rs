use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticatedSessionLease},
    domain::{
        app::{NewApp, UpdateApp},
        app_sub::{NewAppSub, SubscriptionChange},
        auth::Claims,
        configuration::ConfigurationState,
        resource_quota::{
            northward_app_queue::{
                AppQueueQuotaChangeRequest, AppQueueQuotaEdit, AppQueueQuotaPatch,
                AppQueueQuotaPhase,
            },
            QuotaAmount,
        },
    },
    enums::common::Status,
    error::{
        auth::AuthError,
        storage::{StorageError, WriterError},
        NGError,
    },
    ports::{
        app::{AppActivationUpdate, AppQueueAuthority, AppQueueKey, AppQueueScope},
        runtime_quotas::QuotaPublicationGrant,
    },
    web::input::RequestOrigin,
};
use ng_gateway_runtime::{
    admission::{output::Output, ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::{
    admission::ByteBudget as AdmissionByteBudget,
    cancellation::Authority,
    northward::model::QueuePolicy,
    retry::RetryPolicy,
    sdk::{SDK_BOOT_CONTRACT, SDK_VERSION},
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    sqlx::{self, Connection},
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, DbErr,
    RuntimeErr, Statement,
};
use serde_json::json;
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;
use uuid::Uuid;

#[tokio::test]
async fn the_same_app_cannot_commit_two_subscriptions() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let repository = installed.open_repository().await?;
    let apps = repository.app_configuration_store();
    let app = apps
        .create(NewApp {
            plugin_id: 1,
            name: "one subscription".into(),
            description: None,
            config: json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    let subscriptions = repository.app_subscriptions();
    let expected = subscriptions.owner(app.id).await?;
    let budget = ByteBudget::try_new(64 * 1024)?;
    let receiving = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))?;
    let create = |priority| SubscriptionChange::Create {
        input: NewAppSub {
            app_id: app.id,
            all_devices: true,
            device_ids: None,
            priority,
        },
        expected,
    };
    let (first, second) = tokio::join!(
        subscriptions.commit(create(3), receiving.clone(), None),
        subscriptions.commit(create(7), receiving.clone(), None),
    );
    let expected_priority = match (first, second) {
        (Ok(id), Err(NGError::ConfigurationConflict(_))) if id == app.id => 3,
        (Err(NGError::ConfigurationConflict(_)), Ok(id)) if id == app.id => 7,
        other => {
            return Err(
                format!("expected one successful write and one conflict, got {other:?}").into(),
            )
        }
    };
    drop(subscriptions);
    drop(apps);
    repository.close().await?;
    let reopened = installed.open_repository().await?;
    let stored = reopened
        .app_subscriptions()
        .find_by_app_id(app.id)
        .await?
        .ok_or("missing winning subscription")?;
    assert_eq!(stored.priority, expected_priority);
    let configuration = reopened.app_configuration_store();
    assert!(configuration.next_startup_app(None).await?.is_some());
    assert!(configuration
        .next_startup_app(Some(app.id))
        .await?
        .is_none());
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn recovery_fences_ambiguous_legacy_subscriptions_without_discarding_them(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let configuration = repository.app_configuration_store();
    let app = configuration
        .create(NewApp {
            plugin_id: 1,
            name: "ambiguous subscription".into(),
            description: None,
            config: json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO app_sub(id,app_id,all_devices,priority) VALUES(91,?,1,3),(92,?,0,7)",
        [app.id.into(), app.id.into()],
    ))
    .await?;
    drop(configuration);
    db.close().await?;
    repository.close().await?;

    let reopened = installed.open_repository().await?;
    let configuration = reopened.app_configuration_store();
    let row = configuration
        .next_startup_app(None)
        .await?
        .ok_or("missing original app")?;
    assert!(matches!(
        row.subscription,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(configuration
        .next_startup_app(Some(app.id))
        .await?
        .is_none());
    let subscriptions = reopened.app_subscriptions();
    assert!(matches!(
        subscriptions.find_by_app_id(app.id).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    let original = ByteBudget::try_new(64 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    assert!(matches!(
        subscriptions.preimage(91, &receiving).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(
        subscriptions
            .commit(SubscriptionChange::Delete { id: 91 }, receiving, None)
            .await?,
        app.id
    );
    let survivor = subscriptions
        .find_by_app_id(app.id)
        .await?
        .ok_or("explicit delete removed the surviving subscription")?;
    assert_eq!(
        (survivor.id, survivor.all_devices, survivor.priority),
        (92, false, 7)
    );
    reopened.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_preparation_releases_the_reader_and_fences_changed_app_revisions(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let repository = installed.open_repository().await?;
    let app = repository
        .app_configuration_store()
        .create(NewApp {
            plugin_id: 1,
            name: "subscription writer".into(),
            description: None,
            config: json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    let app_id = app.id;
    let mut options = ConnectOptions::new(installed.url());
    options.max_connections(1);
    let competitor = Database::connect(options).await?;
    let subscriptions = repository.app_subscriptions();
    let actual = subscriptions.owner(app_id).await?;
    let budget = ByteBudget::try_new(64 * 1024)?;
    let receiving = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))?;
    let make = |expected| SubscriptionChange::Create {
        input: NewAppSub {
            app_id,
            all_devices: true,
            device_ids: None,
            priority: 3,
        },
        expected,
    };
    let deadline = Some(Instant::now() + Duration::from_secs(5));
    competitor
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE app SET desired_revision=desired_revision+1 WHERE id=?",
            [app_id.into()],
        ))
        .await?;
    assert!(matches!(
        subscriptions
            .commit(make(actual), receiving.clone(), deadline)
            .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(subscriptions.find_by_app_id(app_id).await?.is_none());
    let latest = subscriptions.owner(app_id).await?;
    assert_eq!(latest.desired_revision, actual.desired_revision + 1);
    assert_eq!(
        subscriptions
            .commit(make(latest), receiving, deadline)
            .await?,
        app_id
    );
    competitor.close().await?;
    repository.close().await?;
    let reopened = installed.open_repository().await?;
    let stored = reopened
        .app_subscriptions()
        .find_by_app_id(app_id)
        .await?
        .ok_or("missing original subscription after reopen")?;
    assert!(stored.all_devices);
    assert_eq!(stored.priority, 3);
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn log_targets_use_their_pool() -> Result<(), Box<dyn Error>> {
    let configured = InstalledSqlite::new().await?;
    let separate = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(configured.path()).await?;
    let other = separate.open_repository().await?;
    let app = repository
        .app_configuration_store()
        .create(NewApp {
            plugin_id: 1,
            name: "scope-fixture".into(),
            description: None,
            config: json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [SDK_BOOT_CONTRACT.into(), SDK_VERSION.into(), "a".repeat(64).into()],
    ))
    .await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) \
         VALUES(1,1,'scope-fixture','{}','{}')",
    ))
    .await?;

    let lookup = repository.scoped_log_targets();
    assert!(lookup.app_exists(app.id).await?);
    assert!(lookup.channel_exists(1).await?);
    let isolated = other.scoped_log_targets();
    assert!(!isolated.app_exists(app.id).await?);
    assert!(!isolated.channel_exists(1).await?);
    drop(db);
    repository.close().await?;
    other.close().await?;
    Ok(())
}

#[tokio::test]
async fn app_queue_fence_rolls_back() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let policy = QueuePolicy::default();
    let retry = serde_json::to_value(RetryPolicy::default())?;
    let config = json!({"observed": "exact returned config"});
    let apps = repository.app_configuration_store();
    let created = apps
        .create(NewApp {
            plugin_id: 1,
            name: "fenced queue edit".into(),
            description: None,
            config: config.clone(),
            retry_policy: RetryPolicy::default(),
            queue_policy: policy,
        })
        .await?;
    let app = apps
        .change_status(created.id, Status::Disabled, created.revision)
        .await?;
    drop(apps);
    let reader = repository.app_queue_reader();
    let writer = repository.app_queue_store();
    let scope = AppQueueScope {
        app_id: app.id,
        actor_id: 41,
    };
    let start = reader
        .source(app.id)
        .await?
        .ok_or("missing installed app")?;
    let request = AppQueueQuotaChangeRequest {
        request_id: Uuid::new_v4(),
        edit: AppQueueQuotaEdit {
            expected_revision: start.desired_revision,
            patch: AppQueueQuotaPatch {
                latest_capacity: Some(QuotaAmount(u64::from(policy.latest_capacity) + 1)),
                ..Default::default()
            },
        },
    };
    let key = AppQueueKey::Request(request.request_id);
    let fence_calls = Arc::new(AtomicUsize::new(0));
    let refuse = || quota_authority(&fence_calls, 2);
    let error = writer.commit(scope, request, refuse()?).await;
    assert!(matches!(
        error,
        Err(NGError::Authentication(AuthError::Forbidden))
    ));
    assert_eq!(fence_calls.load(Ordering::Relaxed), 1);

    let restored = reader.source(app.id).await?.ok_or("missing rollback app")?;
    assert_eq!(restored.desired_revision, start.desired_revision);
    assert_eq!(restored.applied_revision, start.applied_revision);
    assert_eq!(restored.state, start.state);
    assert_eq!(restored.policy, policy);
    assert!(reader.status(scope, key).await?.is_none());

    let accept = || quota_authority(&fence_calls, 1);
    let committed = writer
        .commit(scope, request, accept()?)
        .await?
        .ok_or("missing recovered commit")?;
    assert_eq!(fence_calls.load(Ordering::Relaxed), 2);
    let receipt = committed.receipt();
    assert_eq!(receipt.edit, request.edit);
    assert_eq!(receipt.desired_revision.0, start.desired_revision.0 + 1);
    assert_eq!(receipt.phase, AppQueueQuotaPhase::DesiredCommitted);
    assert_eq!(committed.activation.revision, receipt.desired_revision.0);
    assert_eq!(committed.activation.id, app.id);
    assert_eq!(committed.activation.plugin_id, 1);
    assert_eq!(committed.activation.name, "fenced queue edit");
    assert_eq!(committed.activation.config, config);
    assert_eq!(committed.activation.retry_policy, retry);
    assert_eq!(
        committed.activation.queue_policy,
        serde_json::to_value(committed.desired)?
    );
    let stored = reader
        .status(scope, key)
        .await?
        .ok_or("missing recovered receipt")?;
    assert_eq!(stored.receipt.operation_id, receipt.operation_id);
    assert!(stored.current.is_none());
    let wrong_actor = AppQueueScope {
        actor_id: 42,
        ..scope
    };
    assert!(reader.status(wrong_actor, key).await?.is_none());
    assert!(reader
        .status(wrong_actor, AppQueueKey::Operation(receipt.operation_id))
        .await?
        .is_none());

    assert!(writer.commit(scope, request, refuse()?).await?.is_none());
    let mut conflict = request;
    conflict.edit.patch.latest_capacity = Some(QuotaAmount(u64::from(policy.latest_capacity) + 2));
    assert!(matches!(
        writer.commit(scope, conflict, refuse()?).await,
        Err(NGError::ConfigurationConflict(reason))
            if reason == "App queue request ID was already used for another edit"
    ));
    assert_eq!(fence_calls.load(Ordering::Relaxed), 2);
    let saved = reader.source(app.id).await?.ok_or("missing saved app")?;
    assert_eq!(saved.desired_revision, receipt.desired_revision);
    assert_eq!(saved.policy, committed.desired);
    drop(db);
    repository.close().await?;
    Ok(())
}

#[tokio::test]
async fn app_revision_cas_retains_last_applied_when_activation_fails() -> Result<(), Box<dyn Error>>
{
    let installed = InstalledSqlite::new().await?;
    let (repository, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let apps = repository.app_configuration_store();
    let reader = repository.app_queue_reader();
    let created = apps
        .create(NewApp {
            plugin_id: 1,
            name: "test".into(),
            description: None,
            config: json!({}),
            retry_policy: RetryPolicy::default(),
            queue_policy: QueuePolicy::default(),
        })
        .await?;
    assert_eq!(created.revision, 1);

    let edit = |name: &str, config, revision: u64| UpdateApp {
        id: created.id,
        name: name.into(),
        description: None,
        config,
        retry_policy: RetryPolicy::default(),
        queue_policy: None,
        expected_revision: revision.to_string(),
    };
    let desired = apps
        .update(
            edit("test", json!({"trusted_client_certs": ["public-cert"]}), 1),
            1,
        )
        .await?;
    assert_eq!(desired.revision, 2);
    let pending = reader
        .source(created.id)
        .await?
        .ok_or("missing pending revision")?;
    assert_eq!(pending.state, ConfigurationState::Pending);
    assert!(matches!(
        apps.update(edit("stale", json!({}), 1), 1).await,
        Err(NGError::ConfigurationConflict(reason))
            if reason == format!("app {} revision conflict: expected 1, actual 2", created.id)
    ));
    apps.record_activation(created.id, 2, AppActivationUpdate::Activating)
        .await?;
    apps.record_activation(created.id, 2, AppActivationUpdate::Applied(Status::Enabled))
        .await?;
    let active = reader
        .source(created.id)
        .await?
        .ok_or("missing applied revision")?;
    assert_eq!(active.applied_revision, Some(QuotaAmount(2)));

    let next = apps
        .update(edit("test", json!({"trusted_client_certs": []}), 2), 2)
        .await?;
    assert_eq!(next.revision, 3);
    apps.record_activation(
        created.id,
        3,
        AppActivationUpdate::Failed("certificate validation failed"),
    )
    .await?;
    let failed = reader
        .source(created.id)
        .await?
        .ok_or("missing failed revision")?;
    assert_eq!(failed.state, ConfigurationState::Failed);
    assert_eq!(failed.applied_revision, Some(QuotaAmount(2)));
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT activation_error FROM app WHERE id = ?",
            [created.id.into()],
        ))
        .await?
        .ok_or("missing failed configuration diagnostic")?;
    let reason: Option<String> = row.try_get("", "activation_error")?;
    assert_eq!(reason.as_deref(), Some("certificate validation failed"));
    Ok(())
}

#[tokio::test]
async fn deleting_an_app_owns_its_extensions_and_rolls_back_child_cleanup_on_failure(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (owner, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let deletion = owner.app_deletion();
    let (removed, retained) = (101, 102);
    for app_id in [removed, retained] {
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy)
             VALUES(?,1,'test','{}','{}','{}')",
            [app_id.into()],
        ))
        .await?;
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO app_sub(app_id) VALUES(?)",
            [app_id.into()],
        ))
        .await?;
        owner
            .app_extensions()
            .upsert(
                app_id,
                "shared".into(),
                json!(app_id),
                Instant::now() + Duration::from_secs(5),
            )
            .await?;
    }

    db.execute_unprepared(
        "CREATE TRIGGER refuse_app_deletion BEFORE DELETE ON app
         BEGIN SELECT RAISE(ABORT, 'fixture refused app deletion'); END",
    )
    .await?;
    assert!(matches!(
        deletion.delete(removed).await,
        Err(NGError::StorageError(StorageError::DBError(error)))
            if error.to_string().contains("fixture refused app deletion")
    ));
    assert_eq!(app_row_counts(&db, removed).await?, (1, 1, 1));

    db.execute_unprepared("DROP TRIGGER refuse_app_deletion")
        .await?;
    deletion.delete(removed).await?;
    assert_eq!(app_row_counts(&db, removed).await?, (0, 0, 0));
    assert_eq!(app_row_counts(&db, retained).await?, (1, 1, 1));
    let extensions = owner
        .app_extensions()
        .get_many(retained, &["shared"], 1, 512)
        .await?;
    assert_eq!(extensions.get("shared"), Some(&json!(retained)));
    owner.close().await?;
    Ok(())
}

#[tokio::test]
async fn app_delete_retains_both_sqlite_causes_and_retires_the_failed_checkout(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (owner, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let deletion = owner.app_deletion();
    db.execute_unprepared(
        "INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy)
         VALUES(101,1,'test','{}','{}','{}')",
    )
    .await?;
    db.execute_unprepared("INSERT INTO app_sub(app_id) VALUES(101)")
        .await?;
    owner
        .app_extensions()
        .upsert(
            101,
            "shared".into(),
            json!(101),
            Instant::now() + Duration::from_secs(5),
        )
        .await?;
    db.execute_unprepared(
        "INSERT INTO quota_alarm_app_sample
         (app_id,monitor_id,monitor_elapsed_ms,sampled_at_ms,history_saturated)
         VALUES(101,'00000000-0000-4000-8000-000000000001',0,1,0)",
    )
    .await?;
    db.execute_unprepared(
        "CREATE TRIGGER refuse_app_deletion BEFORE DELETE ON app
         BEGIN SELECT RAISE(ROLLBACK, 'fixture automatically rolled back app deletion'); END",
    )
    .await?;
    let witness_sql = "SELECT receipt FROM gateway_writer_witness WHERE singleton=1";
    let prior: Vec<u8> = sqlx::query_scalar(witness_sql)
        .fetch_one(db.get_sqlite_connection_pool())
        .await?;

    let error = match deletion.delete(101).await {
        Err(error) => error,
        Ok(()) => return Err(IoError::other("SQLite unexpectedly deleted the app").into()),
    };
    let NGError::StorageError(StorageError::Writer(WriterError::TransactionRollback {
        operation_id,
        failure,
    })) = &error
    else {
        return Err(error.into());
    };
    assert!(matches!(
        failure.rollback.downcast_ref::<DbErr>(),
        Some(DbErr::Query(RuntimeErr::SqlxError(error)))
            if error.as_database_error().is_some_and(|cause| cause.code().as_deref() == Some("1")
                && cause.message().contains("cannot rollback - no transaction is active")
            )
    ));
    let Some(NGError::StorageError(StorageError::DBError(primary))) =
        failure.primary.downcast_ref::<NGError>()
    else {
        return Err(error.into());
    };
    assert!(matches!(
        primary.downcast_ref::<DbErr>(),
        Some(DbErr::Exec(RuntimeErr::SqlxError(error)))
            if error.as_database_error().is_some_and(|cause| cause.code().as_deref() == Some("1811")
                && cause.message() == "fixture automatically rolled back app deletion"
            )
    ));
    let mut replacement = db.get_sqlite_connection_pool().acquire().await?;
    assert!(!replacement.is_in_transaction());
    let count_samples = "SELECT COUNT(*) FROM quota_alarm_app_sample WHERE app_id=101";
    let retained_samples: i64 = sqlx::query_scalar(count_samples)
        .fetch_one(&mut *replacement)
        .await?;
    assert_eq!(retained_samples, 1);
    let retained_receipt: Vec<u8> = sqlx::query_scalar(witness_sql)
        .fetch_one(&mut *replacement)
        .await?;
    assert_eq!(retained_receipt, prior);
    assert_ne!(retained_receipt.as_slice(), operation_id.as_bytes());
    drop(replacement);
    assert_eq!(app_row_counts(&db, 101).await?, (1, 1, 1));

    db.execute_unprepared("DROP TRIGGER refuse_app_deletion")
        .await?;
    deletion.delete(101).await?;
    assert_eq!(app_row_counts(&db, 101).await?, (0, 0, 0));
    let removed_samples: i64 = sqlx::query_scalar(count_samples)
        .fetch_one(db.get_sqlite_connection_pool())
        .await?;
    assert_eq!(removed_samples, 0);
    owner.close().await?;
    db.close().await?;
    let (restarted, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    assert_eq!(app_row_counts(&db, 101).await?, (0, 0, 0));
    db.close().await?;
    restarted.close().await?;
    Ok(())
}

async fn app_row_counts(db: &DatabaseConnection, app_id: i32) -> Result<(i64, i64, i64), DbErr> {
    let counts = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT (SELECT COUNT(*) FROM app WHERE id=?) AS apps,
                    (SELECT COUNT(*) FROM app_sub WHERE app_id=?) AS subscriptions,
                    (SELECT COUNT(*) FROM app_ext WHERE app_id=?) AS extensions",
            [app_id.into(), app_id.into(), app_id.into()],
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("application row counts".into()))?;
    Ok((
        counts.try_get("", "apps")?,
        counts.try_get("", "subscriptions")?,
        counts.try_get("", "extensions")?,
    ))
}

/// Observe the check at its original transaction boundary while exercising the actual grant revision.
#[derive(Debug)]
struct QuotaOrigin {
    budget: ByteBudget,
    calls: Arc<AtomicUsize>,
    at: Instant,
}
impl RequestOrigin for QuotaOrigin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.budget
    }
    fn received_at(&self) -> Instant {
        self.at
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn check(&self) -> StdResult<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn output_owner(&self) -> StdResult<Output> {
        Err(StdErrorKind::Unsupported.into())
    }
}

fn quota_authority(
    calls: &Arc<AtomicUsize>,
    expected: i64,
) -> Result<AppQueueAuthority, Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let origin = Shared::try_new(&original, || QuotaOrigin {
        budget: original.clone(),
        calls: Arc::clone(calls),
        at: Instant::now(),
    })?;
    let session = Arc::new(AuthenticatedSessionLease {
        principal: AuthenticatedPrincipal {
            user_id: 1,
            credential_generation: 1,
            bootstrap_required: false,
            claims: Claims {
                jti: Uuid::nil().to_string(),
                sub: "queue".into(),
                iss: "queue".into(),
                aud: None,
                exp: 0,
                nbf: 0,
                iat: 0,
                user_id: "1".into(),
                username: "queue".into(),
                access_token_expire: 0,
            },
        },
        cancellation: Authority::new(AdmissionByteBudget::try_new(64 * 1024)?)?,
    });
    let (_, current) = watch::channel(1);
    Ok(AppQueueAuthority {
        request: origin.map(|value| value as &dyn RequestOrigin),
        stopping: Arc::new(AtomicBool::new(false)),
        grant: QuotaPublicationGrant::new(session, current, expected),
    })
}
