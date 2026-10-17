use super::*;
use futures::FutureExt;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement, TransactionTrait,
};
use std::{error::Error, time::Duration};
use tokio::task::JoinSet;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

async fn database() -> TestResult<DatabaseConnection> {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1).sqlx_logging(false);
    let db = Database::connect(options).await?;
    db.execute(Statement::from_string(DatabaseBackend::Sqlite,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_capacity_is_reserved_for_the_response_before_starting_a_request() -> TestResult {
    let db = database().await?;
    let blocked = db.begin().await?;
    let mut budget = limits();
    budget.max_pending = 8;
    budget.max_bytes = budget.max_request_bytes + budget.max_result_bytes;
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), budget)?;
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
    let pause = Arc::new(ReplyPublicationPause::default());
    *hub.owner.state.reply_publication_pause.lock().await = Some(Arc::clone(&pause));
    let client = hub.client(1);
    assert_eq!(client.len().await?, 0);
    tokio::time::timeout(Duration::from_secs(1), pause.published.notified()).await?;
    let mut next = Box::pin(client.len());
    let immediate = next.as_mut().now_or_never();
    pause.resume.notify_one();
    if let Some(result) = immediate {
        hub.shutdown().await?;
        panic!("the accepted result left a producer quota owner behind: {result:?}");
    }
    assert_eq!(next.await?, 0);
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_expires_queued_work_but_shutdown_retains_started_sql_until_join() -> TestResult {
    let db = database().await?;
    let blocked = db.begin().await?;
    let hub = HostExtensionStoreHub::new(db.clone(), tokio::runtime::Handle::current(), limits())?;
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
    assert_eq!(hub.owner.state.pending.available_permits(), 4);
    assert_eq!(hub.owner.state.bytes.available_permits(), 8192);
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
    assert!(hub.owner.state.pending.available_permits() < 2);
    active.await?;
    assert!(!client.exists("cancelled").await?);
    hub.shutdown().await?;
    assert_eq!(hub.owner.state.pending.available_permits(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_without_a_tokio_runtime_uses_the_host_database_and_timer() -> TestResult {
    let db = database().await?;
    let hub = HostExtensionStoreHub::new(db, tokio::runtime::Handle::current(), limits())?;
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
    db.close().await?;
    assert!(matches!(
        hub.client(1).len().await,
        Err(NorthwardError::StorageError { .. })
    ));
    hub.owner
        .completion
        .lock()
        .await
        .join
        .as_ref()
        .ok_or("missing actor")?
        .abort();
    for _ in 0..2 {
        assert!(matches!(
            hub.shutdown().await,
            Err(NGError::ShutdownError(_))
        ));
    }
    Ok(())
}
