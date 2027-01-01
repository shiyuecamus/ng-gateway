//! Complete by-ID read semantics and actual temporary/native ownership only.
//! Terminal rows are inert TEMP projections; no registration or event transition is executed.

use super::{
    super::load,
    fixture::{Fixture, TestResult},
    ControlError, SqliteControlOperations,
};
use crate::{control_operation::history::baseline, writer::SqliteWriter};
use mpsc::Sender;
use ng_gateway_models::identity::OperationId;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite::registered_target;
use sea_orm::{sqlx, DbErr, TransactionTrait};
use serde_json::Value;
use sqlx::Error as SqlxError;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use uuid::Uuid;

const CREATED: &str = "2026-10-30T01:02:03.123456789+00:00";
const DEADLOCK_GUARD: Duration = Duration::from_secs(10);

/// Each projection shape has independent prepared metadata and a real native scope.
async fn terminal(overrides: &[(&str, &str)]) -> TestResult<Fixture> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(9, "user:7", "control", "read-terminal", CREATED)
        .await?;
    let mut fields = overrides.to_vec();
    for (column, expression) in [("state", "'failedBeforeDispatch'"), ("event_count", "2")] {
        if !fields.iter().any(|(name, _)| *name == column) {
            fields.push((column, expression));
        }
    }
    fixture.project_operation(&fields).await?;
    Ok(fixture)
}

/// This is the actual caller's original data domain, independent of native and row budgets.
fn receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}

/// Quote test JSON without parsing or normalizing its native duplicate/error behavior.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Occupy real bytes rather than mocking the receiving admission result.
fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let free = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, free, |_| 0)
}

/// Compare original error families before their complete native messages.
fn category(error: &ControlError) -> &'static str {
    match error {
        ControlError::ReceivingCapacity => "capacity",
        ControlError::Encoding(_) => "encoding",
        ControlError::Binding(_) => "binding",
        ControlError::InvalidInput(_) => "input",
        ControlError::Database(DbErr::Type(_)) => "type",
        ControlError::Database(DbErr::Query(_)) => "query",
        ControlError::Database(DbErr::Conn(_)) => "connection",
        ControlError::Database(DbErr::ConnectionAcquire(_)) => "acquire",
        _ => "other",
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_id_complete_terminal_matches_native_get_and_never_queries_events() -> TestResult {
    let cancellation = quoted(
        r#"{"requestId":"00000000-0000-0000-0000-000000000008","principal":"user:7","idempotencyKey":"cancel","reason":"ordinary metadata","requestedAt":"2026-10-30T01:03:04+00:00"}"#,
    );
    let fixture = terminal(&[
        (
            "client_request",
            "'{\"same\":1,\"same\":2,\"array\":[null,true,2.5]}'",
        ),
        (
            "target_snapshot",
            &quoted(&serde_json::to_string(&registered_target(
                "user:7",
                "18446744073709551615",
            ))?),
        ),
        (
            "completion_fingerprint",
            "'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'",
        ),
        ("cancellation_json", &cancellation),
    ])
    .await?;
    // A history/events query would fail at native preparation; by-ID must not touch this view.
    sqlx::query("CREATE TEMP VIEW control_operation_event AS SELECT 1 AS forbidden_history_column")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let receipt = receiving(&original)?;
    let expected = load(&fixture.db, OperationId::try_from(Uuid::from_u128(9))?)
        .await?
        .ok_or_else(|| IoError::other("native terminal row absent"))?
        .operation;
    let actual = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
        .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
        .await?
        .ok_or_else(|| IoError::other("received terminal row absent"))?;
    assert_eq!(
        serde_json::to_value(&*actual)?,
        serde_json::to_value(&expected)?
    );
    assert!(actual.state.is_terminal());
    assert_eq!(
        serde_json::from_str::<Value>(actual.client_request.text())?["same"],
        2
    );
    assert_eq!(actual.event_count, 2);
    assert_eq!(
        receipt.bytes(),
        0,
        "success must keep its own temporary result receipt"
    );
    assert!(actual.retained().bytes() > 0);
    drop(actual);
    drop(expected);
    assert!(OperationId::try_from(Uuid::nil()).is_err());
    let absent = OperationId::try_from(Uuid::from_u128(12345))?;
    assert!(load(&fixture.db, absent).await?.is_none());
    assert!(
        SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .read_operation(absent, &receipt)
            .await?
            .is_none()
    );
    assert_eq!(receipt.bytes(), 0);
    fixture.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_id_terminal_still_decodes_all_fields_binding_limits_and_six_tail_limits() -> TestResult
{
    let cases: &[&[(&str, &str)]] = &[
        &[("principal", "NULL"), ("client_request", "'{'")],
        &[("scope", "1"), ("idempotency_key", "NULL")],
        &[
            ("client_request", "'{\"broken\":]'"),
            ("max_footprints", "0"),
        ],
        &[("binding_json", "'{'"), ("max_footprints", "0")],
        &[("max_footprints", "0"), ("max_binding_bytes", "'bad'")],
        &[("max_binding_bytes", "0")],
        &[("configuration_revision", "0"), ("state", "'bad'")],
        &[("state", "'bad'"), ("max_events", "0")],
        &[("phase", "'bad'"), ("event_count", "-1")],
        &[("event_count", "-1"), ("created_at", "'bad'")],
        &[("max_events", "0"), ("max_event_bytes", "'bad'")],
        &[("max_event_bytes", "0")],
        &[("remaining_bytes", "-1")],
        &[("max_request_bytes", "0")],
        &[("max_json_depth", "0")],
        &[("max_json_nodes", "0")],
    ];
    for fields in cases {
        let fixture = terminal(fields).await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let expected = load(&fixture.db, OperationId::try_from(Uuid::from_u128(9))?)
            .await
            .err()
            .ok_or_else(|| IoError::other("bad terminal projection accepted by original getter"))?;
        let actual = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
            .await
            .err()
            .ok_or_else(|| IoError::other("complete reader skipped a bad terminal field"))?;
        assert_eq!(category(&actual), category(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        drop(actual);
        drop(expected);
        drop(receipt);
        fixture.close().await?;
    }
    let operation_omissions: &[&[&str]] = &[
        &["completion_fingerprint"],
        &["cancellation_json"],
        &["phase"],
        &["completion_fingerprint", "cancellation_json", "phase"],
    ];
    for omitted in operation_omissions {
        let fixture = terminal(&[]).await?;
        fixture.omit_operation_columns(omitted).await?;
        fixture.project_inert_events(&[]).await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let expected = load(&fixture.db, OperationId::try_from(Uuid::from_u128(9))?)
            .await?
            .ok_or_else(|| IoError::other("native optional-column row absent"))?
            .operation;
        let actual = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
            .await?
            .ok_or_else(|| IoError::other("received optional-column row absent"))?;
        assert_eq!(
            serde_json::to_value(&*actual)?,
            serde_json::to_value(&expected)?
        );
        assert!(
            actual.completion_fingerprint.is_none()
                && actual.cancellation.is_none()
                && actual.phase.is_none()
        );
        assert_eq!(receipt.bytes(), 0);
        drop(actual);
        drop(expected);
        let transaction = fixture.db.begin().await?;
        let expected =
            baseline::history(&transaction, OperationId::try_from(Uuid::from_u128(9))?).await?;
        let actual = SqliteControlOperations::history(
            &transaction,
            OperationId::try_from(Uuid::from_u128(9))?,
            &receipt,
        )
        .await?;
        assert!(expected.is_some() && actual.is_some());
        assert_eq!(
            serde_json::to_value(&actual)?,
            serde_json::to_value(&expected)?
        );
        drop(actual);
        drop(expected);
        transaction.rollback().await?;
        drop(receipt);
        fixture.close().await?;
    }
    let event_omissions: &[&[&str]] = &[
        &["completion_fingerprint"],
        &["cancellation_json"],
        &["previous_state"],
        &["phase"],
        &["actor"],
        &["evidence"],
        &[
            "completion_fingerprint",
            "cancellation_json",
            "previous_state",
            "phase",
            "actor",
            "evidence",
        ],
    ];
    for omitted in event_omissions {
        let fixture = terminal(&[]).await?;
        fixture.omit_event_columns(omitted).await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let transaction = fixture.db.begin().await?;
        let expected = baseline::history(&transaction, OperationId::try_from(Uuid::from_u128(9))?)
            .await?
            .ok_or_else(|| IoError::other("native history absent"))?;
        let actual = SqliteControlOperations::history(
            &transaction,
            OperationId::try_from(Uuid::from_u128(9))?,
            &receipt,
        )
        .await?
        .ok_or_else(|| IoError::other("received history absent"))?;
        assert_eq!(
            serde_json::to_value(&actual)?,
            serde_json::to_value(&expected)?
        );
        assert_eq!(actual.1.len(), 2);
        for event in &actual.1 {
            if omitted.contains(&"completion_fingerprint") {
                assert!(event.completion_fingerprint.is_none());
            }
            if omitted.contains(&"cancellation_json") {
                assert!(event.cancellation.is_none());
            }
            if omitted.contains(&"previous_state") {
                assert!(event.previous_state.is_none());
            }
            if omitted.contains(&"phase") {
                assert!(event.phase.is_none());
            }
            if omitted.contains(&"actor") {
                assert!(event.actor.is_none());
            }
            if omitted.contains(&"evidence") {
                assert!(event.evidence.is_none());
            }
        }
        drop(actual);
        drop(expected);
        transaction.rollback().await?;
        drop(receipt);
        fixture.close().await?;
    }
    // Required columns retain ColumnNotFound; the nullable exception must not turn it into NULL.
    let fixture = terminal(&[]).await?;
    fixture.omit_operation_columns(&["scope"]).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let receipt = receiving(&original)?;
    let expected = load(&fixture.db, OperationId::try_from(Uuid::from_u128(9))?)
        .await
        .err()
        .ok_or_else(|| IoError::other("required native scope accepted"))?;
    let actual = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
        .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
        .await
        .err()
        .ok_or_else(|| IoError::other("required received scope accepted"))?;
    assert_eq!(category(&actual), "query");
    assert_eq!(actual.to_string(), expected.to_string());
    drop(actual);
    drop(expected);
    drop(receipt);
    fixture.close().await?;
    let fixture = terminal(&[]).await?;
    fixture.omit_event_columns(&["reason"]).await?;
    let receipt = receiving(&original)?;
    let transaction = fixture.db.begin().await?;
    let expected = baseline::history(&transaction, OperationId::try_from(Uuid::from_u128(9))?)
        .await
        .err()
        .ok_or_else(|| IoError::other("required native event reason accepted"))?;
    let actual = SqliteControlOperations::history(
        &transaction,
        OperationId::try_from(Uuid::from_u128(9))?,
        &receipt,
    )
    .await
    .err()
    .ok_or_else(|| IoError::other("required received event reason accepted"))?;
    assert_eq!(category(&actual), "query");
    assert_eq!(actual.to_string(), expected.to_string());
    drop(actual);
    drop(expected);
    transaction.rollback().await?;
    drop(receipt);
    fixture.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_id_refusals_recover_and_poll_results_retire_without_growing_final_receipt() -> TestResult
{
    let large = quoted(&format!("{{\"payload\":\"{}\"}}", "z".repeat(64 * 1024)));
    let target = quoted(&serde_json::to_string(&registered_target(
        "user:7",
        &"z".repeat(64 * 1024),
    ))?);
    let fixture = terminal(&[("client_request", &large), ("target_snapshot", &target)]).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let stable = original.used_bytes();
    let rows = occupy(&fixture.rows)?;
    assert!(matches!(
        SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
            .await,
        Err(ControlError::Database(_))
    ));
    drop(rows);
    let pressure = occupy(&original)?;
    assert!(matches!(
        SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
            .await,
        Err(ControlError::ReceivingCapacity)
    ));
    drop(pressure);
    for _ in 0..3 {
        let result = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
            .await?
            .ok_or_else(|| IoError::other("poll result absent"))?;
        assert!(result.retained().bytes() >= 128 * 1024);
        assert_eq!(receipt.bytes(), 0);
        drop(result);
        assert_eq!(
            original.used_bytes(),
            stable,
            "poll result credit must retire before another read"
        );
    }
    let result = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
        .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
        .await?
        .ok_or_else(|| IoError::other("result absent after refusal recovery"))?;
    drop(receipt);
    fixture.close().await?;
    let owned = Shared::try_new(&original, || result)?;
    let alias = owned.clone();
    drop(owned);
    assert_eq!(
        alias.target_snapshot.resolution.device_name.len(),
        64 * 1024
    );
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    // A bad trailing limit must retire the already parsed large graphs, retaining only diagnostics.
    let fixture = terminal(&[
        ("client_request", &large),
        ("target_snapshot", &target),
        ("max_json_nodes", "0"),
    ])
    .await?;
    let receipt = receiving(&original)?;
    let error = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
        .read_operation(OperationId::try_from(Uuid::from_u128(9))?, &receipt)
        .await
        .err()
        .ok_or_else(|| IoError::other("bad trailing limit unexpectedly accepted"))?;
    assert_eq!(category(&error), "input");
    assert!(receipt.bytes() < 64 * 1024);
    drop(error);
    drop(receipt);
    fixture.close().await?;
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Dropping the sender releases the actual native callback on every exit path.
struct ReleaseGate(Option<Sender<()>>);
impl ReleaseGate {
    fn open(&mut self) {
        drop(self.0.take());
    }
}
impl Drop for ReleaseGate {
    fn drop(&mut self) {
        self.open();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_id_arguments_survive_waiter_abort_until_actual_native_reset_and_join() -> TestResult {
    let fixture = Fixture::new().await?;
    // This is the caller's original data domain, independent of real native and row budgets.
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let id = OperationId::try_from(Uuid::from_u128(9))?;
    let copied_bytes = id.to_string().len();
    assert_eq!(receiving.bytes(), 0);

    let entered = Arc::new(Notify::new());
    let retired = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel();
    let mut release = ReleaseGate(Some(sender));
    let native_entered = Arc::clone(&entered);
    let native_retired = Arc::clone(&retired);
    let native_calls = Arc::clone(&calls);
    {
        let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        let mut gate = Some(receiver);
        handle.set_progress_handler(1, move || {
            if let Some(receiver) = gate.take() {
                native_calls.fetch_add(1, Ordering::AcqRel);
                native_entered.notify_one();
                let _released = receiver.recv();
                native_retired.notify_one();
            }
            true
        });
    }
    // There is one physical connection. Its pool ping is a native Ping command,
    // not a SQL statement; no SQL is submitted between arming and this real identity query.
    let database = fixture.db.clone();
    let submitted = receiving.clone();
    let mut waiter = tokio::spawn(async move {
        SqliteControlOperations::new(database.clone(), SqliteWriter::read_only())
            .read_operation(id, &submitted)
            .await
    });
    // The HTTP/caller token cannot accidentally keep the argument receipt alive.
    // On task cancellation, its submitted token and source identifier also retire.
    drop(receiving);
    let reached = timeout(DEADLOCK_GUARD, entered.notified()).await;
    waiter.abort();
    let joined = timeout(DEADLOCK_GUARD, &mut waiter).await;
    let cancelled_before_release = matches!(&joined, Ok(Err(error)) if error.is_cancelled());
    let needs_join = joined.is_err();
    drop(joined);
    let retained_after_abort = original.used_bytes();

    // Release before asserting or propagating errors. Timeouts only guard test
    // deadlocks; neither sleeping nor a timing window supplies the lifetime oracle.
    release.open();
    let callback_retired = if reached.is_ok() {
        Some(timeout(DEADLOCK_GUARD, retired.notified()).await)
    } else {
        None
    };
    let late_join = if needs_join {
        Some(timeout(DEADLOCK_GUARD, &mut waiter).await)
    } else {
        None
    };
    drop(waiter);
    let reset = timeout(DEADLOCK_GUARD, async {
        // Reacquiring this sole connection and completing another SELECT orders
        // after the abandoned statement's real reset and native argument release.
        let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let _: i64 = sqlx::query_scalar("SELECT count(*) FROM control_operation")
            .fetch_one(&mut *connection)
            .await?;
        let mut handle = connection.lock_handle().await?;
        handle.remove_progress_handler();
        Ok::<(), SqlxError>(())
    })
    .await;
    let after_reset = original.used_bytes();
    let closed = timeout(DEADLOCK_GUARD, fixture.close()).await;
    let final_bytes = original.used_bytes();

    reached.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "production by-ID operation read did not reach its native progress gate",
        )
    })?;
    assert!(
        cancelled_before_release,
        "the real waiter must abort and join while its native SELECT remains gated"
    );
    if let Some(result) = callback_retired {
        result.map_err(|_| {
            IoError::new(
                StdErrorKind::TimedOut,
                "native by-ID operation read gate did not retire",
            )
        })?;
    }
    if let Some(result) = late_join {
        result
            .map_err(|_| {
                IoError::new(
                    StdErrorKind::TimedOut,
                    "by-ID operation read waiter did not drain after native gate release",
                )
            })?
            .err()
            .ok_or("aborted by-ID operation read waiter unexpectedly completed")?;
    }
    reset.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "by-ID operation read native reset barrier did not finish",
        )
    })??;
    closed.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "by-ID operation read pool/native scope did not close and join",
        )
    })??;
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(
        retained_after_abort >= baseline + copied_bytes,
        "native operation UUID argument copy lost their credit before actual reset"
    );
    assert_eq!(after_reset, baseline);
    assert_eq!(final_bytes, baseline);
    Ok(())
}
