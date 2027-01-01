//! Pure native fingerprint and real SQLite replay receiving; no registration or control execution.
use super::{
    fixture::{Fixture, TestResult},
    ControlCapacity, ControlError, SqliteControlOperations,
};
use crate::{
    control_operation::{
        canonical_json, encoded_size, history::baseline, invalid, validate_identity,
        FingerprintWriter,
    },
    writer::SqliteWriter,
};
use mpsc::Sender;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite::{intent, registered_target};
use sea_orm::sqlx;
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};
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

const CREATED: &str = "2026-10-30T01:02:03+00:00";
const DEADLOCK_GUARD: Duration = Duration::from_secs(10);

/// Closed original limits, independent from the receiving byte-domain fixture.
fn limits() -> ControlCapacity {
    ControlCapacity {
        max_operations: 16,
        max_bytes: 8 * 1024 * 1024,
        max_event_bytes: 4096,
        max_request_bytes: 4 * 1024 * 1024,
        max_json_depth: 64,
        max_json_nodes: 4096,
        max_footprints: 16,
        max_binding_bytes: 4096,
    }
}

/// An actual caller receipt, not a reconstructed HTTP request.
fn make_receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}

/// Quote persisted fixture bytes without changing native JSON grammar.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Occupy real original-domain storage before testing admission refusal.
fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    Buffer::try_new(
        original,
        original
            .limit()
            .checked_sub(original.used_bytes())
            .ok_or(StdErrorKind::InvalidInput)?,
        |_| 0,
    )
}

/// Preserve the original raw semantic fingerprint as an independent test-only oracle.
fn native_fingerprint(
    principal: &str,
    scope: &str,
    key: &str,
    client_request: &JsonValue,
    limits: &ControlCapacity,
) -> Result<(String, String), ControlError> {
    validate_identity(principal, scope, key, limits)?;
    if !client_request.is_object() {
        return Err(invalid("canonical client request must be an object"));
    }
    let canonical = canonical_json(
        client_request,
        limits.max_request_bytes,
        limits.max_json_depth,
        limits.max_json_nodes,
    )?;
    let identity = serde_json::json!({ "principal": principal, "scope": scope,
        "idempotencyKey": key, "clientRequest": serde_json::from_str::<JsonValue>(&canonical)? });
    // Count JSON escaping of bounded identity labels instead of guessing their overhead.
    let header = serde_json::json!({ "principal": principal, "scope": scope,
        "idempotencyKey": key, "clientRequest": null });
    let identity_limit = (canonical.len() as u64)
        .checked_add(encoded_size(&header, u64::MAX)?)
        .ok_or_else(|| invalid("identity byte limit overflow"))?;
    let fingerprint = hex::encode(Sha256::digest(
        canonical_json(
            &identity,
            identity_limit,
            limits.max_json_depth + 1,
            limits.max_json_nodes + 8,
        )?
        .as_bytes(),
    ));
    Ok((canonical, fingerprint))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn received_fingerprint_keeps_native_bytes_limits_and_first_errors() -> TestResult {
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let receiving = make_receiving(&original)?;
    let bodies = [
        serde_json::json!({}),
        serde_json::json!({"z":[null,true,1.0,-0.0],"a":{"β":"quote\\\"","wide":u64::MAX}}),
        serde_json::from_str(r#"{"same":1,"same":2,"nested":{"b":2,"a":1}}"#)?,
        JsonValue::Null,
    ];
    for body in &bodies {
        for (principal, scope, key) in [
            ("user:7", "control", "request"),
            (" 用户\\\" ", "scope ", "键\\\""),
            ("", "control", "key"),
            ("user:7", "\n", "key"),
        ] {
            for boundary in 0..4 {
                let mut settings = limits();
                match boundary {
                    1 => settings.max_request_bytes = 1,
                    2 => settings.max_json_depth = 1,
                    3 => settings.max_json_nodes = 1,
                    _ => {}
                }
                let expected = native_fingerprint(principal, scope, key, body, &settings);
                let original_body = intent(body);
                let actual = FingerprintWriter::intent(
                    principal,
                    scope,
                    &key.parse()?,
                    &original_body,
                    &settings,
                    &receiving,
                );
                match (expected, actual) {
                    (Ok((canonical, hash)), Ok(digest)) => {
                        assert_eq!(original_body.text(), canonical);
                        assert_eq!(digest.to_string(), hash);
                        assert_eq!(size_of_val(&digest), 32);
                    }
                    (Err(expected), Err(actual)) => {
                        assert_eq!(actual.to_string(), expected.to_string())
                    }
                    _ => return Err(IoError::other("native identity result changed").into()),
                }
            }
        }
    }
    let invalid_limits = ControlCapacity {
        max_operations: 0,
        ..limits()
    };
    let expected = native_fingerprint("", "", "", &JsonValue::Null, &invalid_limits)
        .err()
        .ok_or("native accepted invalid limits")?;
    let actual = FingerprintWriter::intent(
        "",
        "",
        &"valid-key".parse()?,
        &intent(&JsonValue::Null),
        &invalid_limits,
        &receiving,
    )
    .err()
    .ok_or("receiver accepted invalid limits")?;
    assert_eq!(actual.to_string(), expected.to_string());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fingerprint_work_refuses_recovers_and_outputs_retire_independently() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = make_receiving(&original)?;
    let stable = original.used_bytes();
    let body = serde_json::json!({"payload":"z".repeat(32*1024)});
    let pressure = occupy(&original)?;
    assert!(matches!(
        FingerprintWriter::intent(
            "user:7",
            "control",
            &"key".parse()?,
            &intent(&body),
            &limits(),
            &receiving
        ),
        Err(ControlError::ReceivingCapacity)
    ));
    drop(pressure);
    for _ in 0..3 {
        let hash = FingerprintWriter::intent(
            "user:7",
            "control",
            &"key".parse()?,
            &intent(&body),
            &limits(),
            &receiving,
        )?;
        assert_eq!(receiving.bytes(), 0);

        assert_eq!(original.used_bytes(), stable);
        assert_eq!(size_of_val(&hash), 32);
        assert_eq!(original.used_bytes(), stable);
    }
    let hash = FingerprintWriter::intent(
        "user:7",
        "control",
        &"key".parse()?,
        &intent(&body),
        &limits(),
        &receiving,
    )?;
    drop(receiving);
    assert_eq!(
        hash.to_string(),
        native_fingerprint("user:7", "control", "key", &body, &limits())?.1
    );
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Each stored shape gets fresh prepared metadata; no registration API or event writes occur.
async fn saved(body: &JsonValue, changes: &[(&str, &str)]) -> TestResult<Fixture> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(9, "user:7", "control", "saved-key", CREATED)
        .await?;
    let (canonical, fingerprint) =
        native_fingerprint("user:7", "control", "saved-key", body, &limits())?;
    let canonical = quoted(&canonical);
    let fingerprint = quoted(&fingerprint);
    let mut fields = changes.to_vec();
    if !fields.iter().any(|(key, _)| *key == "client_request") {
        fields.push(("client_request", &canonical));
    }
    if !fields.iter().any(|(key, _)| *key == "fingerprint") {
        fields.push(("fingerprint", &fingerprint));
    }
    fields.push(("state", "'failedBeforeDispatch'"));
    fields.push(("event_count", "2"));
    fixture.project_operation(&fields).await?;
    Ok(fixture)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pooled_replay_keeps_complete_error_precedence_and_temporary_last_alias() -> TestResult {
    let body = serde_json::json!({"pointId":9,"value":1.25});
    let target = quoted(&serde_json::to_string(&registered_target(
        "user:7",
        &"x".repeat(64 * 1024),
    ))?);
    let fixture = saved(&body, &[("target_snapshot", &target)]).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = make_receiving(&original)?;
    let stable = original.used_bytes();
    let rows = occupy(&fixture.rows)?;
    assert!(matches!(
        SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .get_by_idempotency(
                "user:7",
                "control",
                &"saved-key".parse()?,
                &intent(&body),
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::Database(_))
    ));
    drop(rows);
    let pressure = occupy(&original)?;
    assert!(matches!(
        SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .get_by_idempotency(
                "user:7",
                "control",
                &"saved-key".parse()?,
                &intent(&body),
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::ReceivingCapacity)
    ));
    drop(pressure);
    for _ in 0..3 {
        let result = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .get_by_idempotency(
                "user:7",
                "control",
                &"saved-key".parse()?,
                &intent(&body),
                &limits(),
                &receiving,
            )
            .await?
            .ok_or("saved intent absent")?;
        assert_eq!(
            serde_json::from_str::<JsonValue>(result.client_request.text())?,
            body
        );
        assert!(result.state.is_terminal());
        assert_eq!(receiving.bytes(), 0);
        drop(result);
        assert_eq!(original.used_bytes(), stable);
    }
    assert!(SqliteControlOperations::find_by_identity(
        &fixture.db,
        "other",
        "control",
        &"saved-key".parse()?,
        &limits(),
        &receiving
    )
    .await?
    .is_none());
    assert!(matches!(
        SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .get_by_idempotency(
                "user:7",
                "control",
                &"saved-key".parse()?,
                &intent(&serde_json::json!({"different":true})),
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::IdempotencyConflict)
    ));
    let result = SqliteControlOperations::find_by_identity(
        &fixture.db,
        "user:7",
        "control",
        &"saved-key".parse()?,
        &limits(),
        &receiving,
    )
    .await?
    .ok_or("identity absent")?;
    drop(receiving);
    fixture.close().await?;
    let held = Shared::try_new(&original, || result)?;
    let alias = held.clone();
    drop(held);
    assert_eq!(
        alias.target_snapshot.resolution.device_name.len(),
        64 * 1024
    );
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    for (column, value) in [
        ("client_request", "'{'"),
        ("max_json_nodes", "0"),
        ("binding_json", "'{'"),
        ("operation_id", "'not-a-uuid'"),
    ] {
        let fixture = saved(
            &body,
            &[
                (column, value),
                (
                    "fingerprint",
                    "'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'",
                ),
            ],
        )
        .await?;
        let receiving = make_receiving(&original)?;
        let expected = baseline::identity(&fixture.db, "user:7", "control", "saved-key", &limits())
            .await
            .err()
            .ok_or("original complete identity decode accepted corrupt row")?;
        let actual = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
            .get_by_idempotency(
                "user:7",
                "control",
                &"saved-key".parse()?,
                &intent(&body),
                &limits(),
                &receiving,
            )
            .await
            .err()
            .ok_or("replay skipped corrupt complete record")?;
        assert!(!matches!(actual, ControlError::IdempotencyConflict));
        assert_eq!(actual.to_string(), expected.to_string());
        drop(actual);
        drop(expected);
        drop(receiving);
        fixture.close().await?;
    }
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
async fn received_identity_arguments_survive_waiter_abort_until_actual_native_reset_and_join(
) -> TestResult {
    let fixture = Fixture::new().await?;
    // This is the caller's original data domain, independent of real native and row budgets.
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let principal = "p".repeat(512);
    let scope = "s".repeat(256);
    let identity_key = "k".repeat(256);
    let copied_bytes = principal.len() + scope.len() + identity_key.len();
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
    let identity_key = identity_key.parse()?;
    let mut waiter = tokio::spawn(async move {
        let limits = ControlCapacity {
            max_operations: 16,
            max_bytes: 8 * 1024 * 1024,
            max_event_bytes: 4096,
            max_request_bytes: 4 * 1024 * 1024,
            max_json_depth: 64,
            max_json_nodes: 4096,
            max_footprints: 16,
            max_binding_bytes: 4096,
        };
        SqliteControlOperations::find_by_identity(
            &database,
            &principal,
            &scope,
            &identity_key,
            &limits,
            &submitted,
        )
        .await
    });
    // The HTTP/caller token cannot accidentally keep the argument receipt alive.
    // On task cancellation, its submitted token and source principal also retire.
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
            "production history identity did not reach its native progress gate",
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
                "native history identity gate did not retire",
            )
        })?;
    }
    if let Some(result) = late_join {
        result
            .map_err(|_| {
                IoError::new(
                    StdErrorKind::TimedOut,
                    "history identity waiter did not drain after native gate release",
                )
            })?
            .err()
            .ok_or("aborted history identity waiter unexpectedly completed")?;
    }
    reset.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "history identity native reset barrier did not finish",
        )
    })??;
    closed.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "history identity pool/native scope did not close and join",
        )
    })??;
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(
        retained_after_abort >= baseline + copied_bytes,
        "native principal/scope/key argument copies lost their credit before actual reset"
    );
    assert_eq!(after_reset, baseline);
    assert_eq!(final_bytes, baseline);
    Ok(())
}
