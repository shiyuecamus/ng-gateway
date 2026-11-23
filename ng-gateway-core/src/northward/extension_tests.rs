use super::super::alarm_monitor::{ExtensionStoreSourceProbe, QuotaAlarmMonitor};
use super::*;
use futures::FutureExt;
use ng_gateway_common::settings::resource_quotas::{configuration, QuotaFileWriter};
use ng_gateway_models::domain::resource_alarm::{
    QuotaAlarm, QuotaAlarmAction, QuotaAlarmPhase, QuotaAlarmRuleEdit, QuotaAlarmScope,
};
use ng_gateway_models::{
    domain::resource_quota::{
        ExtensionStoreQuotaPatch, QuotaAmount, QuotaChangePhase, QuotaEdit, QuotaPolicyWitness,
    },
    settings::Settings,
};
use ng_gateway_repository::resource_alarm::QuotaAlarmStore;
use ng_gateway_repository::resource_quota::{QuotaChange, QuotaIntent};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement, TransactionTrait,
};
use std::{error::Error, time::Duration};
use tokio::task::JoinSet;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const EXTENSION_STORE: QuotaAlarmScope = QuotaAlarmScope::ExtensionStore;

async fn database() -> TestResult<DatabaseConnection> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1).sqlx_logging(false);
    let db = Database::connect(options).await?;
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "CREATE TABLE app_ext (id INTEGER PRIMARY KEY, app_id INTEGER NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, UNIQUE(app_id,key))".to_owned())).await?;
    Ok(db)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_database_cannot_create_an_unbounded_extension_mailbox() -> TestResult {
    let db = database().await?;
    let blocked = db.begin().await?;
    let hub = HostExtensionStoreHub::new(
        db.clone(),
        tokio::runtime::Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    hub.start(&startup()?).await?;
    let mut requests = JoinSet::new();
    for _ in 0..256 {
        let client = hub.client(1);
        requests.spawn(async move { client.exists("probe").await });
    }
    let rejected = matches!(
        tokio::time::timeout(Duration::from_millis(100), requests.join_next()).await,
        Ok(Some(Ok(Err(NorthwardError::ResourceExhausted { .. }))))
    );
    blocked.rollback().await?;
    while let Some(result) = requests.join_next().await {
        let _ = result?;
    }
    hub.shutdown().await?;
    assert!(
        rejected,
        "blocked database admitted all 256 pending requests without a capacity rejection"
    );
    Ok(())
}

fn limits() -> ExtensionStoreSettings {
    ExtensionStoreSettings {
        max_pending: 4,
        max_bytes: 8192,
        max_request_bytes: 1024,
        max_result_bytes: 1024,
        max_keys: 4,
        max_json_depth: 8,
        request_timeout_ms: 250,
    }
}

/// A live policy change must not replace the actor, its SQLite work, or any accepted lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_quota_decrease_and_increase_keep_original_sql_and_mailbox_ownership() -> TestResult {
    let db = database().await?;
    let blocked = db.begin().await?;
    let initial = ExtensionStoreSettings {
        max_pending: 2,
        request_timeout_ms: 5000,
        ..limits()
    };
    let hub = HostExtensionStoreHub::new(db.clone(), tokio::runtime::Handle::current(), initial)?;
    hub.start(&startup()?).await?;
    let a = hub.client(1);
    let b = hub.client(2);
    let owner = hub.quota_snapshot().owner_id;
    let mut first = Box::pin(a.set_raw("old-active", serde_json::json!(1)));
    assert!(first.as_mut().now_or_never().is_none());
    tokio::time::timeout(Duration::from_secs(1), hub.owner.state.started.notified()).await?;
    let mut second = Box::pin(b.set_raw("old-queue", serde_json::json!(2)));
    assert!(second.as_mut().now_or_never().is_none());
    let before = hub.quota_snapshot();
    assert_eq!(before.pending.used.0, 2);
    assert_eq!(before.bytes.used.0, 4096);
    assert!(before.oldest_owner_age_ms.is_some());

    let low = ExtensionStoreSettings {
        max_pending: 1,
        max_bytes: 2048,
        ..initial
    };
    let low_revision = hub.publish_quota(owner, before.policy_revision.0, low)?;
    let draining = hub.quota_snapshot();
    assert_eq!(draining.owner_id, owner);
    assert!(draining.draining);
    assert_eq!(draining.pending.used, before.pending.used);
    assert_eq!(draining.bytes.used, before.bytes.used);
    assert_eq!(draining.pending.available.0, 0);
    assert_eq!(draining.bytes.available.0, 0);
    assert!(matches!(
        a.len().await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert!(matches!(
        hub.publish_quota(owner, before.policy_revision.0, initial),
        Err(NGError::ConfigurationConflict(_))
    ));

    let bytes_only = ExtensionStoreSettings {
        max_pending: 3,
        ..low
    };
    let bytes_revision = hub.publish_quota(owner, low_revision, bytes_only)?;
    assert!(matches!(
        b.len().await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    let refused = hub.quota_snapshot();
    let [count, bytes] = refused.recent_refusals.as_slice() else {
        return Err("expected two rejection reasons".into());
    };
    assert_eq!(count.reason, Reason::CountLimit);
    assert_eq!(count.policy_revision.0, low_revision);
    assert_eq!(count.used.map(|value| value.0), Some(2));
    assert_eq!(bytes.reason, Reason::AggregateBytes);
    assert_eq!(bytes.policy_revision.0, bytes_revision);
    assert_eq!(bytes.used.map(|value| value.0), Some(4096));

    let high = ExtensionStoreSettings {
        max_pending: 3,
        max_bytes: 6144,
        ..initial
    };
    assert!(matches!(
        hub.publish_quota(uuid::Uuid::nil(), bytes_revision, high),
        Err(NGError::ConfigurationConflict(_))
    ));
    let high_revision = hub.publish_quota(owner, bytes_revision, high)?;
    assert_eq!(
        hub.publish_quota(owner, high_revision, high)?,
        high_revision
    );
    let mut third = Box::pin(a.set_raw("new-queue", serde_json::json!(3)));
    assert!(third.as_mut().now_or_never().is_none());
    let saturated = hub.quota_snapshot();
    assert!(!saturated.draining);
    assert_eq!(saturated.owner_id, owner);
    assert_eq!(
        saturated.pending.used.0, 3,
        "increased limit exceeds the original startup capacity"
    );
    assert_eq!(saturated.bytes.used.0, 6144);
    blocked.rollback().await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(first, second, third)
    })
    .await??;
    assert_eq!(a.get_raw("old-active").await?, Some(serde_json::json!(1)));
    assert_eq!(b.get_raw("old-queue").await?, Some(serde_json::json!(2)));
    assert_eq!(a.get_raw("new-queue").await?, Some(serde_json::json!(3)));
    let released = hub.quota_snapshot();
    assert_eq!(released.pending.used.0, 0);
    assert_eq!(released.bytes.used.0, 0);
    assert_eq!(released.pending.peak.0, 3);
    assert_eq!(released.bytes.peak.0, 6144);
    assert!(released.oldest_owner_age_ms.is_none());
    assert!(released.last_retirement_age_ms.is_some());
    assert_eq!(released.refusals_total.0, 2);
    let json = serde_json::to_value(&released)?;
    assert_eq!(json["pending"]["peak"], "3");
    assert_eq!(json["bytes"]["limit"], "6144");
    assert_eq!(json["policyRevision"], high_revision.to_string());
    hub.shutdown().await?;
    assert!(!hub.quota_snapshot().accepting);
    Ok(())
}

/// Already admitted operations keep their original result and timeout contract through SQLite.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_operation_policy_preserves_queued_result_and_original_deadline() -> TestResult {
    let db = database().await?;
    let initial = ExtensionStoreSettings {
        request_timeout_ms: 5000,
        ..limits()
    };
    let hub = HostExtensionStoreHub::new(db.clone(), tokio::runtime::Handle::current(), initial)?;
    hub.start(&startup()?).await?;
    let client = hub.client(6);
    let original = serde_json::json!("x".repeat(320));
    client.set_raw("legacy", original.clone()).await?;
    let block = db.begin().await?;
    let mut active = Box::pin(client.len());
    assert!(active.as_mut().now_or_never().is_none());
    let mut queued = Box::pin(client.get_raw("legacy"));
    assert!(queued.as_mut().now_or_never().is_none());

    let previous = hub.quota_snapshot();
    let next = ExtensionStoreSettings {
        max_request_bytes: 96,
        max_result_bytes: 64,
        max_keys: 1,
        max_json_depth: 1,
        request_timeout_ms: 25,
        ..initial
    };
    let revision = hub.publish_quota(previous.owner_id, previous.policy_revision.0, next)?;
    assert!(matches!(
        client.get_many_raw(&["legacy", "another"]).await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert!(matches!(
        client
            .set_raw("too-deep", serde_json::json!({"nested": 1}))
            .await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert!(matches!(
        client.set_raw("too-long", original.clone()).await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    let timeout = tokio::time::timeout(Duration::from_secs(2), client.exists("legacy")).await?;
    assert!(matches!(
        timeout,
        Err(NorthwardError::Timeout { timeout_ms: 25, .. })
    ));
    let in_progress = hub.quota_snapshot();
    assert_eq!(in_progress.pending.used.0, 2);
    assert_eq!(in_progress.bytes.used.0, 4096);
    assert_eq!(
        in_progress.refusals_total.0, 3,
        "a captured timeout is not quota exhaustion"
    );

    block.rollback().await?;
    let (count, value) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(active, queued)
    })
    .await??;
    assert_eq!(count, 1);
    assert_eq!(value, Some(original.clone()));
    let stable = ExtensionStoreSettings {
        request_timeout_ms: 5000,
        ..next
    };
    let stable_revision = hub.publish_quota(previous.owner_id, revision, stable)?;
    assert!(matches!(
        client.get_raw("legacy").await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert!(!client.exists("too-deep").await?);
    assert!(!client.exists("too-long").await?);
    let restored_revision = hub.publish_quota(previous.owner_id, stable_revision, initial)?;
    assert!(restored_revision > stable_revision);
    assert_eq!(client.get_raw("legacy").await?, Some(original));
    hub.shutdown().await?;
    Ok(())
}

/// Rejection records are bounded independently from truthful non-payload totals.
#[tokio::test]
async fn extension_refusal_window_evicts_details_without_losing_counts_or_leaking_keys(
) -> TestResult {
    let db = database().await?;
    let initial = limits();
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), initial)?;
    hub.start(&startup()?).await?;
    let client = hub.client(1);
    let key = "not-a-diagnostic-payload".repeat(60);
    for extra in 0..40 {
        let input = format!("{key}{}", "x".repeat(extra));
        for _ in 0..2 {
            assert!(matches!(
                client.exists(&input).await,
                Err(NorthwardError::ResourceExhausted { .. })
            ));
        }
    }
    let sample = hub.quota_snapshot();
    assert_eq!(sample.recent_refusals.len(), 32);
    assert_eq!(sample.refusals_total.0, 80);
    assert_eq!(sample.refusals_evicted.0, 16);
    assert!(sample
        .recent_refusals
        .iter()
        .all(|record| record.occurrences.0 == 2 && record.reason == Reason::RequestBytes));
    assert!(!serde_json::to_string(&sample)?.contains("not-a-diagnostic-payload"));
    assert_eq!(sample.pending.used.0, 0);
    assert_eq!(client.len().await?, 0);
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_capacity_is_reserved_for_the_response_before_starting_a_request() -> TestResult {
    let db = database().await?;
    let blocked = db.begin().await?;
    let mut budget = limits();
    budget.max_pending = 8;
    budget.max_bytes = budget.max_request_bytes + budget.max_result_bytes;
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), budget)?;
    hub.start(&startup()?).await?;
    let client = hub.client(1);
    let mut first = Box::pin(client.len());
    assert!(first.as_mut().now_or_never().is_none());
    assert!(matches!(
        client.len().await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    blocked.rollback().await?;
    assert_eq!(first.await?, 0);
    assert_eq!(client.len().await?, 0);
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_settled_reply_has_no_lingering_producer_admission() -> TestResult {
    let db = database().await?;
    let mut budget = limits();
    budget.request_timeout_ms = 5000;
    budget.max_bytes = budget.max_request_bytes + budget.max_result_bytes;
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), budget)?;
    hub.start(&startup()?).await?;
    let pause = Arc::new(ReplyPublicationPause::default());
    *hub.owner.state.reply_publication_pause.lock().await = Some(Arc::clone(&pause));
    let client = hub.client(1);
    assert_eq!(client.len().await?, 0);
    tokio::time::timeout(Duration::from_secs(1), pause.published.notified()).await?;
    let successful = hub.quota_snapshot();
    assert_eq!(successful.successful_handoffs.0, 1);
    assert!(successful.last_successful_handoff_age_ms.is_some());
    assert_eq!(successful.pending.used.0, 0);
    let mut next = Box::pin(client.len());
    let immediate = next.as_mut().now_or_never();
    pause.resume.notify_one();
    if let Some(result) = immediate {
        hub.shutdown().await?;
        panic!("the accepted result left a producer quota owner behind: {result:?}");
    }
    assert_eq!(next.await?, 0);
    assert_eq!(hub.quota_snapshot().successful_handoffs.0, 2);
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_expires_queued_work_but_shutdown_retains_started_sql_until_join() -> TestResult {
    let db = database().await?;
    let blocked = db.begin().await?;
    let hub = HostExtensionStoreHub::new(db.clone(), tokio::runtime::Handle::current(), limits())?;
    hub.start(&startup()?).await?;
    let client = hub.client(1);
    let mut started = Box::pin(client.set_raw("started", serde_json::json!(1)));
    assert!(started.as_mut().now_or_never().is_none());
    tokio::time::timeout(Duration::from_secs(1), hub.owner.state.started.notified()).await?;
    let mut queued = Box::pin(client.set_raw("expired", serde_json::json!(2)));
    assert!(queued.as_mut().now_or_never().is_none());
    let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(started, queued)
    })
    .await?;
    assert!(
        matches!(first, Err(NorthwardError::Timeout { operation, .. }) if operation.contains("submitted"))
    );
    assert!(
        matches!(second, Err(NorthwardError::Timeout { operation, .. }) if operation.contains("no database operation"))
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), hub.shutdown())
            .await
            .is_err()
    );
    assert!(matches!(
        client.set_raw("after-stop", serde_json::json!(3)).await,
        Err(NorthwardError::NotConnected)
    ));
    blocked.rollback().await?;
    tokio::time::timeout(Duration::from_secs(2), hub.shutdown()).await??;
    let stored =
        AppExtRepository::get_many(&db, 1, &["started", "expired", "after-stop"], 4, 1024).await?;
    assert_eq!(
        stored,
        HashMap::from([("started".into(), serde_json::json!(1))])
    );
    assert_eq!(hub.quota_snapshot().pending.available.0, 4);
    assert_eq!(hub.quota_snapshot().bytes.available.0, 8192);
    let retired = hub.quota_snapshot();
    assert_eq!(
        retired.successful_handoffs.0, 0,
        "SQL may complete after the timeout receipt without a successful caller handover"
    );
    assert!(retired.last_successful_handoff_age_ms.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_before_execution_never_mutates_storage_and_receipts_keep_capacity(
) -> TestResult {
    let db = database().await?;
    let blocked = db.begin().await?;
    let mut budget = limits();
    budget.request_timeout_ms = 5000;
    budget.max_pending = 2;
    let hub = HostExtensionStoreHub::new(db.clone(), tokio::runtime::Handle::current(), budget)?;
    hub.start(&startup()?).await?;
    let client = hub.client(1);
    let mut active = Box::pin(client.set_raw("active", serde_json::json!(1)));
    assert!(active.as_mut().now_or_never().is_none());
    tokio::time::timeout(Duration::from_secs(1), hub.owner.state.started.notified()).await?;
    let mut cancelled = Box::pin(client.set_raw("cancelled", serde_json::json!(2)));
    assert!(cancelled.as_mut().now_or_never().is_none());
    drop(cancelled);
    blocked.rollback().await?;
    // Completion leaves the receipt in its bounded oneshot until the caller accepts it.
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(hub.quota_snapshot().pending.available.0 < 2);
    active.await?;
    assert!(!client.exists("cancelled").await?);
    hub.shutdown().await?;
    assert_eq!(hub.quota_snapshot().pending.available.0, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_without_a_tokio_runtime_uses_the_host_database_and_timer() -> TestResult {
    let db = database().await?;
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), limits())?;
    hub.start(&startup()?).await?;
    let client = hub.client(1);
    let native = std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        futures::executor::block_on(async {
            client
                .set_raw("credential", serde_json::json!({"version": 1}))
                .await?;
            client.get_raw("credential").await
        })
    });
    let value = tokio::task::spawn_blocking(move || native.join())
        .await?
        .map_err(|_| "plugin thread panicked")??;
    assert_eq!(value, Some(serde_json::json!({"version": 1})));
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn input_and_legacy_result_limits_reject_without_partial_success() -> TestResult {
    let db = database().await?;
    let hub = HostExtensionStoreHub::new(db.clone(), tokio::runtime::Handle::current(), limits())?;
    hub.start(&startup()?).await?;
    let client = hub.client(1);
    assert!(matches!(
        client
            .set_raw("big", serde_json::json!("a".repeat(2048)))
            .await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    let mut deep = serde_json::json!(true);
    for _ in 0..9 {
        deep = serde_json::json!([deep]);
    }
    assert!(matches!(
        client.set_raw("deep", deep).await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert!(matches!(
        client.get_many_raw(&["1", "2", "3", "4", "5"]).await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert_eq!(client.len().await?, 0);
    AppExtRepository::upsert(&db, 1, "legacy".into(), serde_json::json!("a".repeat(2048))).await?;
    assert!(matches!(
        client.get_raw("legacy").await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert_eq!(client.keys().await?, vec!["legacy"]);
    client.set_raw("legacy", serde_json::json!(42)).await?;
    assert_eq!(client.get_raw("legacy").await?, Some(serde_json::json!(42)));
    assert_eq!(hub.client(2).get_raw("legacy").await?, None);
    for key in ["a", "b", "c", "d"] {
        client.set_raw(key, serde_json::json!(1)).await?;
    }
    assert!(matches!(
        client.keys().await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    assert_eq!(client.clear().await?, 5);
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn deepest_advertised_value_roundtrips_without_exhausting_the_internal_decoder() -> TestResult
{
    let db = database().await?;
    let mut budget = limits();
    budget.max_json_depth = 64;
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), budget)?;
    hub.start(&startup()?).await?;
    let client = hub.client(1);
    let mut value = serde_json::json!(true);
    for _ in 0..63 {
        value = serde_json::json!([value]);
    }
    client.set_raw("deepest", value.clone()).await?;
    assert_eq!(client.get_raw("deepest").await?, Some(value.clone()));
    assert!(matches!(
        client.set_raw("exceeded", serde_json::json!([value])).await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn database_and_join_failures_never_turn_into_success_on_retry() -> TestResult {
    let db = database().await?;
    let hub = HostExtensionStoreHub::new(db.clone(), tokio::runtime::Handle::current(), limits())?;
    hub.start(&startup()?).await?;
    db.close().await?;
    assert!(matches!(
        hub.client(1).len().await,
        Err(NorthwardError::StorageError { .. })
    ));
    assert!(hub.quota_snapshot().accepting);
    hub.owner
        .completion
        .lock()
        .await
        .join
        .as_ref()
        .ok_or("missing actor")?
        .abort();
    tokio::time::timeout(Duration::from_secs(1), hub.tx.closed()).await?;
    let exited = hub.quota_snapshot();
    assert!(!exited.accepting);
    assert!(matches!(
        hub.publish_quota(exited.owner_id, exited.policy_revision.0, limits()),
        Err(NGError::ServiceUnavailable)
    ));
    assert!(matches!(
        hub.client(1)
            .exists(&"x".repeat(limits().max_request_bytes + 1))
            .await,
        Err(NorthwardError::NotConnected)
    ));
    assert_eq!(hub.quota_snapshot().refusals_total, exited.refusals_total);
    for _ in 0..2 {
        assert!(matches!(
            hub.shutdown().await,
            Err(NGError::StdError(error)) if error.downcast_ref::<Arc<NGError>>()
                .is_some_and(|cause| matches!(cause.as_ref(), NGError::JoinError(join) if join.is_cancelled()))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn preparation_is_taskless_and_closed_preparation_never_reactivates() -> TestResult {
    let db = database().await?;
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), limits())?;
    {
        let completion = hub.owner.completion.lock().await;
        assert!(completion.prepared.is_some());
        assert!(completion.join.is_none());
    }
    assert!(matches!(
        hub.client(1).len().await,
        Err(NorthwardError::NotConnected)
    ));
    hub.shutdown().await?;
    assert!(matches!(
        hub.start(&startup()?).await,
        Err(NGError::InvalidStateError(_))
    ));
    hub.shutdown().await?;
    let completion = hub.owner.completion.lock().await;
    assert!(completion.prepared.is_none() && completion.join.is_none());
    Ok(())
}

/// Exercise the real mailbox, SQLite boot tables, alarm observer and reply handoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_utilization_alarm_requires_new_business_progress_after_pressure() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (options, db) = alarm_database(directory.path()).await?;
    db.execute_unprepared(
        "UPDATE quota_alarm_rule SET fire_after_ms=1000,recover_after_ms=1000,
         enabled=CASE WHEN id=1 THEN 1 ELSE 0 END",
    )
    .await?;

    let runtime = tokio::runtime::Handle::current();
    let hub = HostExtensionStoreHub::new(
        db.clone(),
        runtime.clone(),
        ExtensionStoreSettings {
            max_pending: 2,
            request_timeout_ms: 10_000,
            ..limits()
        },
    )?;
    let context = startup()?;
    hub.start(&context).await?;
    let hold = Arc::new(ReplyPublicationPause::default());
    *hub.owner.state.reply_publication_pause.lock().await = Some(Arc::clone(&hold));
    let client = hub.client(1);
    assert_eq!(client.len().await?, 0);
    tokio::time::timeout(Duration::from_secs(1), hold.published.notified()).await?;
    let mut first = Box::pin(client.exists("first"));
    let mut second = Box::pin(client.exists("second"));
    assert!(first.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());
    assert!(matches!(
        client.len().await,
        Err(NorthwardError::ResourceExhausted { .. })
    ));
    let saturated = hub.quota_snapshot();
    assert_eq!(saturated.pending.used.0, 2);
    assert_eq!(saturated.refusals_total.0, 1);
    let monitor = QuotaAlarmMonitor::default();
    monitor
        .start(
            &db,
            hub.clone(),
            &runtime,
            &context,
            alarm_source(directory.path())?,
            Arc::new(ng_gateway_common::metrics::NGMetricsHub::new()?),
        )
        .await?;
    let firing = wait_for_alarm(&db, |alarm| alarm.phase == QuotaAlarmPhase::Firing).await?;
    assert_eq!(firing.owner_id, saturated.owner_id);
    assert!(monitor.health(EXTENSION_STORE.resource()).current);
    let expires = chrono::Utc::now() + chrono::Duration::seconds(15);
    let acknowledge = QuotaAlarmAction {
        acknowledge: true,
        silence_until: Some(expires),
        reason: "Investigating original storage pressure".into(),
    };
    let too_long = QuotaAlarmAction {
        silence_until: Some(chrono::Utc::now() + chrono::Duration::days(2)),
        ..acknowledge.clone()
    };
    assert!(matches!(
        QuotaAlarmStore::administer(&db, EXTENSION_STORE, firing.id, too_long, 1, || Ok(())).await,
        Err(NGError::ConfigurationError(_))
    ));
    assert!(matches!(
        QuotaAlarmStore::administer(
            &db,
            EXTENSION_STORE,
            firing.id,
            acknowledge.clone(),
            1,
            || { Err(ng_gateway_error::auth::AuthError::Forbidden.into()) }
        )
        .await,
        Err(NGError::Authentication(
            ng_gateway_error::auth::AuthError::Forbidden
        ))
    ));
    assert_eq!(
        QuotaAlarmStore::latest(&db, EXTENSION_STORE)
            .await?
            .as_slice(),
        std::slice::from_ref(&firing)
    );
    let acknowledged = QuotaAlarmStore::administer(
        &db,
        EXTENSION_STORE,
        firing.id,
        acknowledge.clone(),
        1,
        || Ok(()),
    )
    .await?;
    assert_eq!(acknowledged.phase, QuotaAlarmPhase::Acknowledged);
    assert_eq!(acknowledged.acknowledged_by, Some(1));
    assert_eq!(acknowledged.silenced_until, Some(expires));
    assert_eq!(
        QuotaAlarmStore::administer(&db, EXTENSION_STORE, firing.id, acknowledge, 1, || Ok(()))
            .await?,
        acknowledged,
    );

    hold.resume.notify_one();
    assert_eq!(tokio::try_join!(first, second)?, (false, false));
    let draining_cleared = wait_for_alarm(&db, |alarm| {
        alarm.phase == QuotaAlarmPhase::Acknowledged && alarm.recovery.is_some()
    })
    .await?;
    let witness = draining_cleared.recovery.ok_or("missing recovery window")?;
    tokio::time::sleep(Duration::from_millis(1150)).await;
    let current = QuotaAlarmStore::latest(&db, EXTENSION_STORE).await?;
    assert_eq!(
        current.first().ok_or("missing acknowledged alarm")?.phase,
        QuotaAlarmPhase::Acknowledged,
    );
    assert_eq!(
        hub.quota_snapshot().successful_handoffs,
        witness.successful_handoffs_at_start
    );

    assert!(!client.exists("fresh-business-work").await?);
    let recovered = wait_for_alarm(&db, |alarm| alarm.phase == QuotaAlarmPhase::Recovered).await?;
    assert_eq!(recovered.id, firing.id);
    assert_eq!(recovered.owner_id, firing.owner_id);
    assert_eq!(
        recovered
            .recovered_with_successful_handoffs
            .ok_or("missing actual new reply handoff")?,
        hub.quota_snapshot().successful_handoffs
    );
    monitor.stop().await?;
    hub.shutdown().await?;
    db.close().await?;

    let reopened = Database::connect(options).await?;
    ng_gateway_storage::boot::initialize(&reopened).await?;
    let history = QuotaAlarmStore::latest(&reopened, EXTENSION_STORE).await?;
    assert_eq!(history, [recovered]);
    let audit = reopened
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT json_extract(event,'$.phase') AS phase FROM quota_alarm_event ORDER BY sequence",
        ))
        .await?
        .iter()
        .map(|event| event.try_get::<String>("", "phase"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(audit, ["PENDING", "FIRING", "ACKNOWLEDGED", "RECOVERED"]);
    let events = QuotaAlarmStore::events(&reopened, EXTENSION_STORE, firing.id).await?;
    assert_eq!(events.len(), 4);
    let operator = events
        .iter()
        .find(|event| event.event["kind"] == "operator")
        .ok_or("missing authorized manual action")?;
    assert_eq!(operator.event["actorId"], 1);
    assert_eq!(operator.event["phase"], "ACKNOWLEDGED");
    assert!(matches!(
        QuotaAlarmStore::administer(
            &reopened,
            EXTENSION_STORE,
            firing.id,
            QuotaAlarmAction {
                acknowledge: true,
                silence_until: None,
                reason: "Duplicate after recovery".into(),
            },
            1,
            || Ok(()),
        )
        .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    let previous = QuotaAlarmStore::rules(&reopened, EXTENSION_STORE)
        .await?
        .into_iter()
        .find(|rule| rule.id == 1)
        .ok_or("missing startup alarm rule")?;
    let edit = QuotaAlarmRuleEdit {
        rule_id: previous.id,
        expected_revision: previous.revision,
        enabled: true,
        high_threshold: 750,
        clear_threshold: 650,
        fire_after_ms: previous.fire_after_ms,
        recover_after_ms: previous.recover_after_ms,
    };
    let changed =
        QuotaAlarmStore::edit_rule(&reopened, EXTENSION_STORE, edit, 1, || Ok(())).await?;
    assert_eq!(changed.revision.0, previous.revision.0 + 1);
    assert_eq!(changed.high_threshold, 750);
    assert!(matches!(
        QuotaAlarmStore::edit_rule(&reopened, EXTENSION_STORE, edit, 1, || Ok(())).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    let rule_events =
        QuotaAlarmStore::rule_events(&reopened, EXTENSION_STORE, edit.rule_id).await?;
    assert_eq!(rule_events.len(), 1);
    assert_eq!(rule_events[0].event["previous"]["highThreshold"], 800);
    assert_eq!(rule_events[0].event["next"]["highThreshold"], 750);
    Ok(())
}

/// Read real refusal deltas and actual stalled charges from the same live observer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_and_progress_alarms_follow_actual_original_owner_facts() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (_, db) = alarm_database(directory.path()).await?;
    for sql in [
        "UPDATE quota_alarm_rule SET enabled=CASE WHEN id IN (5,6) THEN 1 ELSE 0 END,
          fire_after_ms=1000,recover_after_ms=1000",
        "UPDATE quota_alarm_rule SET high_threshold=2,clear_threshold=1 WHERE id=5",
        "UPDATE quota_alarm_rule SET high_threshold=500,clear_threshold=250 WHERE id=6",
    ] {
        db.execute_unprepared(sql).await?;
    }
    let runtime = tokio::runtime::Handle::current();
    let hub = HostExtensionStoreHub::new(
        db.clone(),
        runtime.clone(),
        ExtensionStoreSettings {
            max_pending: 2,
            request_timeout_ms: 12_000,
            ..limits()
        },
    )?;
    let context = startup()?;
    hub.start(&context).await?;
    let hold = Arc::new(ReplyPublicationPause::default());
    *hub.owner.state.reply_publication_pause.lock().await = Some(Arc::clone(&hold));
    let client = hub.client(1);
    assert_eq!(client.len().await?, 0);
    tokio::time::timeout(Duration::from_secs(1), hold.published.notified()).await?;

    let mut first = Box::pin(client.exists("active-charge-one"));
    let mut second = Box::pin(client.exists("active-charge-two"));
    assert!(first.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());
    let monitor = QuotaAlarmMonitor::default();
    monitor
        .start(
            &db,
            hub.clone(),
            &runtime,
            &context,
            alarm_source(directory.path())?,
            Arc::new(ng_gateway_common::metrics::NGMetricsHub::new()?),
        )
        .await?;
    for _ in 0..34 {
        assert!(matches!(
            client.len().await,
            Err(NorthwardError::ResourceExhausted { .. })
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let refusals = wait_for_alarm(&db, |alarm| {
        alarm.rule_id == 5 && alarm.phase == QuotaAlarmPhase::Firing
    })
    .await?;
    let stalled = wait_for_alarm(&db, |alarm| {
        alarm.rule_id == 6 && alarm.phase == QuotaAlarmPhase::Firing
    })
    .await?;
    assert_eq!(refusals.owner_id, stalled.owner_id);
    assert_eq!(hub.quota_snapshot().refusals_total.0, 34);

    hold.resume.notify_one();
    assert_eq!(tokio::try_join!(first, second)?, (false, false));
    for id in [refusals.id, stalled.id] {
        wait_for_alarm(&db, |alarm| alarm.id == id && alarm.recovery.is_some()).await?;
    }
    assert_eq!(client.len().await?, 0);
    for id in [refusals.id, stalled.id] {
        let recovered = wait_for_alarm(&db, |alarm| {
            alarm.id == id && alarm.phase == QuotaAlarmPhase::Recovered
        })
        .await?;
        assert_eq!(
            recovered
                .recovered_with_successful_handoffs
                .map(|value| value.0),
            Some(4)
        );
    }
    monitor.stop().await?;
    hub.shutdown().await?;
    db.close().await?;
    Ok(())
}

async fn alarm_database(
    path: &std::path::Path,
) -> TestResult<(ConnectOptions, DatabaseConnection)> {
    let mut options = ConnectOptions::new(format!(
        "sqlite://{}?mode=rwc",
        path.join("quota.sqlite").display()
    ));
    options.max_connections(2).sqlx_logging(false);
    let db = Database::connect(options.clone()).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    Ok((options, db))
}

/// Keep real TOML persistence, desired policy and original worker receipt independent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configuration_alarm_windows_follow_real_file_and_runtime_resolution() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (_, db) = alarm_database(directory.path()).await?;
    db.execute_unprepared(
        "UPDATE quota_alarm_rule SET enabled=CASE WHEN id IN (7,8) THEN 1 ELSE 0 END,
          fire_after_ms=1000,recover_after_ms=1000",
    )
    .await?;
    let file = directory.path().join("gateway.toml");
    let original = "[general.northward.extension_store]\nmax_pending = 7\n";
    std::fs::write(&file, original)?;
    let settings = Settings::new(file.to_string_lossy().into_owned())?;
    let runtime = tokio::runtime::Handle::current();
    let hub = HostExtensionStoreHub::new(
        db.clone(),
        runtime.clone(),
        settings.general.northward.extension_store,
    )?;
    let startup = startup()?;
    hub.start(&startup).await?;
    let running = hub.quota_snapshot();
    let patch = ExtensionStoreQuotaPatch {
        max_pending: Some(QuotaAmount(4)),
        ..Default::default()
    };
    let source = configuration::<ExtensionStoreQuotaPatch>(&settings)?.source_hash;
    let prepared = QuotaFileWriter::open(&settings)?.prepare(source.as_deref(), patch)?;
    let desired = prepared.desired();
    let intent = QuotaIntent {
        source_id: prepared.source_id(),
        source_after: prepared.after_hash().to_owned(),
        previous: prepared.current(),
        desired,
        edit: QuotaEdit {
            expected_source_hash: source,
            expected_owner_id: running.owner_id,
            expected_policy_revision: running.policy_revision,
            patch,
        },
    };
    let mut operation = QuotaChange::prepare(&db, 1, Uuid::new_v4(), intent).await?;
    // A real independent TOML edit defeats the original before hash.
    std::fs::write(&file, original.to_owned() + "# External edit\n")?;
    assert!(matches!(
        prepared.persist(|| Ok(())),
        Err(NGError::ConfigurationConflict(_))
    ));
    operation
        .advance(&db, QuotaChangePhase::RecoveryRequired, None)
        .await?;
    assert_eq!(hub.quota_snapshot().pending.limit.0, 7);
    let monitor = QuotaAlarmMonitor::default();
    monitor
        .start(
            &db,
            hub.clone(),
            &runtime,
            &startup,
            alarm_source(directory.path())?,
            Arc::new(ng_gateway_common::metrics::NGMetricsHub::new()?),
        )
        .await?;
    let unresolved = wait_for_alarm(&db, |item| {
        item.rule_id == 8 && item.phase == QuotaAlarmPhase::Firing
    })
    .await?;
    assert!(QuotaAlarmStore::latest(&db, EXTENSION_STORE)
        .await?
        .into_iter()
        .all(|item| item.rule_id != 7));

    // Restore the fixture's input and reconcile the original idempotent edit.
    std::fs::write(&file, original)?;
    let prepared = QuotaFileWriter::open(&settings)?
        .prepare(operation.intent.edit.expected_source_hash.as_deref(), patch)?;
    assert_eq!(prepared.after_hash(), operation.intent.source_after);
    let writer = prepared.persist(|| Ok(()))?;
    operation
        .advance(&db, QuotaChangePhase::DesiredCommitted, None)
        .await?;
    assert_eq!(
        writer.confirm_persisted::<ExtensionStoreQuotaPatch>(&operation.intent.source_after)?,
        desired
    );
    let mismatch = wait_for_alarm(&db, |item| {
        item.rule_id == 7 && item.phase == QuotaAlarmPhase::Firing
    })
    .await?;
    assert_eq!(hub.quota_snapshot().pending.limit.0, 7);
    assert_eq!(unresolved.owner_id, mismatch.owner_id);

    let revision = hub.publish_quota(running.owner_id, running.policy_revision.0, desired)?;
    let observed = hub.quota_snapshot();
    assert_eq!(observed.owner_id, running.owner_id);
    assert_eq!(observed.policy_revision.0, revision);
    assert_eq!(observed.pending.limit.0, 4);
    assert!(observed.has_policy(&desired));
    operation
        .advance(
            &db,
            QuotaChangePhase::Applied,
            Some(QuotaPolicyWitness {
                owner_id: observed.owner_id,
                policy_revision: observed.policy_revision,
            }),
        )
        .await?;
    drop(writer);
    for id in [unresolved.id, mismatch.id] {
        let existing =
            wait_for_alarm(&db, |alarm| alarm.id == id && alarm.recovery.is_some()).await?;
        assert_eq!(existing.phase, QuotaAlarmPhase::Firing);
    }
    assert_eq!(hub.quota_snapshot().successful_handoffs.0, 0);
    assert_eq!(hub.client(1).len().await?, 0);
    for id in [unresolved.id, mismatch.id] {
        let terminal = wait_for_alarm(&db, |alarm| {
            alarm.id == id && alarm.phase == QuotaAlarmPhase::Recovered
        })
        .await?;
        assert_eq!(
            terminal.recovered_with_successful_handoffs,
            Some(QuotaAmount(1))
        );
    }
    monitor.stop().await?;
    hub.shutdown().await?;
    db.close().await?;
    Ok(())
}

fn alarm_source(directory: &std::path::Path) -> TestResult<ExtensionStoreSourceProbe> {
    let settings = Settings::new(
        directory
            .join("gateway.toml")
            .to_string_lossy()
            .into_owned(),
    )?;
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(32 * 1024 * 1024)?;
    Ok(ExtensionStoreSourceProbe::new(settings, budget))
}

/// Actual edits to the chosen TOML report drift without publishing an unapproved policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_source_drift_uses_real_file_witness_and_never_auto_applies() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (_, db) = alarm_database(directory.path()).await?;
    db.execute_unprepared(
        "UPDATE quota_alarm_rule SET enabled=CASE WHEN id=9 THEN 1 ELSE 0 END,
          fire_after_ms=1000,recover_after_ms=1000",
    )
    .await?;
    let file = directory.path().join("gateway.toml");
    let original = "[general.northward.extension_store]\nmax_pending = 7\n";
    std::fs::write(&file, original)?;
    let settings = Settings::new(file.to_string_lossy().into_owned())?;
    let runtime = tokio::runtime::Handle::current();
    let hub = HostExtensionStoreHub::new(
        db.clone(),
        runtime.clone(),
        settings.general.northward.extension_store,
    )?;
    let context = startup()?;
    hub.start(&context).await?;
    let metrics = Arc::new(ng_gateway_common::metrics::NGMetricsHub::new()?);
    let before_sampling = String::from_utf8(metrics.gather_prometheus_text()?.body)?;
    assert!(!before_sampling.contains(
        "ng_gateway_extension_store_alarm_observation_timestamp_seconds{kind=\"journal\"}",
    ));
    let monitor = QuotaAlarmMonitor::default();
    monitor
        .start(
            &db,
            hub.clone(),
            &runtime,
            &context,
            alarm_source(directory.path())?,
            Arc::clone(&metrics),
        )
        .await?;
    wait_for_alarm_health(&monitor, |health| health.source_available && health.current).await?;

    std::fs::write(&file, "unterminated = \"\n")?;
    wait_for_alarm_health(&monitor, |health| !health.source_available).await?;
    assert!(QuotaAlarmStore::latest(&db, EXTENSION_STORE)
        .await?
        .is_empty());
    assert_eq!(hub.quota_snapshot().pending.limit.0, 7);
    db.execute_unprepared(
        "CREATE TRIGGER reject_alarm_observation BEFORE INSERT ON quota_alarm
         BEGIN SELECT RAISE(ABORT, 'isolated persistence fault'); END",
    )
    .await?;
    std::fs::write(&file, original.replace("= 7", "= 4"))?;
    wait_for_alarm_health(&monitor, |health| {
        health.source_available && health.persistence_unavailable
    })
    .await?;
    let failed = String::from_utf8(metrics.gather_prometheus_text()?.body)?;
    assert!(failed.contains("ng_gateway_extension_store_alarm_storage_fault 1"));
    assert!(failed.contains(
        "ng_gateway_extension_store_alarm_observation_timestamp_seconds{kind=\"journal\"} "
    ));
    db.execute_unprepared("DROP TRIGGER reject_alarm_observation")
        .await?;
    wait_for_alarm_health(&monitor, |health| health.source_available && health.current).await?;
    let resumed = String::from_utf8(metrics.gather_prometheus_text()?.body)?;
    assert!(resumed.contains("ng_gateway_extension_store_alarm_storage_fault 0"));
    let drift = wait_for_alarm(&db, |item| {
        item.rule_id == 9 && item.phase == QuotaAlarmPhase::Firing
    })
    .await?;
    assert_eq!(hub.quota_snapshot().owner_id, drift.owner_id);
    assert_eq!(hub.quota_snapshot().pending.limit.0, 7);
    assert_eq!(hub.quota_snapshot().policy_revision.0, 1);

    std::fs::write(&file, original)?;
    let clearing =
        wait_for_alarm(&db, |item| item.id == drift.id && item.recovery.is_some()).await?;
    assert_eq!(clearing.phase, QuotaAlarmPhase::Firing);
    assert_eq!(hub.client(1).len().await?, 0);
    let end = wait_for_alarm(&db, |item| {
        item.id == drift.id && item.phase == QuotaAlarmPhase::Recovered
    })
    .await?;
    assert_eq!(end.recovered_with_successful_handoffs, Some(QuotaAmount(1)));
    monitor.stop().await?;
    hub.shutdown().await?;
    db.close().await?;
    Ok(())
}

async fn wait_for_alarm_health(
    monitor: &QuotaAlarmMonitor,
    condition: impl Fn(ng_gateway_models::domain::resource_alarm::QuotaAlarmHealth) -> bool,
) -> TestResult {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if condition(monitor.health(EXTENSION_STORE.resource())) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;
    Ok(())
}

async fn wait_for_alarm(
    db: &DatabaseConnection,
    mut visible: impl FnMut(&QuotaAlarm) -> bool,
) -> TestResult<QuotaAlarm> {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if let Some(alarm) = QuotaAlarmStore::latest(db, EXTENSION_STORE)
                .await?
                .into_iter()
                .find(&mut visible)
            {
                return Ok(alarm);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?
}

/// Explicit original start witnesses; each test remains independent of process globals.
fn startup() -> TestResult<ng_gateway_models::lifecycle::StartupContext> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(4096).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    Ok(ng_gateway_models::lifecycle::StartupContext {
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation: ng_gateway_runtime::cancellation::Cancellation::scope(None, budget)?,
    })
}
