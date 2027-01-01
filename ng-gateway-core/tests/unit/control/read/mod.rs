//! Actual complete reads and local wait ownership only; no control execution or Session.
use super::*;
use mpsc::Sender;
use ng_gateway_models::identity::OperationId;
use serde_json::Value as JsonValue;
use uuid::Uuid;
#[path = "../read_inputs.rs"]
mod fixture;
use fixture::{Fixture, TestResult};
use sea_orm::sqlx::{self, Error as SqlxError};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    sync::mpsc,
};
use tokio::{task, time::timeout};

const DEADLOCK_GUARD: Duration = Duration::from_secs(10);

/// A closed test case changes only a read projection or local cancellation/deadline state.
struct WaitCase {
    projection: Option<&'static str>,
    state: ControlOperationState,
    cancelled: bool,
    expired: bool,
}

/// Every terminal decision follows the same complete native record decode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_keeps_full_snapshot_for_terminal_unknown_deadline_and_cancel() -> TestResult {
    let cases = [
        WaitCase {
            projection: None,
            state: ControlOperationState::FailedBeforeDispatch,
            cancelled: false,
            expired: false,
        },
        WaitCase {
            projection: Some("'indeterminate'"),
            state: ControlOperationState::Indeterminate,
            cancelled: false,
            expired: false,
        },
        WaitCase {
            projection: Some("'registered'"),
            state: ControlOperationState::Registered,
            cancelled: false,
            expired: true,
        },
        WaitCase {
            projection: Some("'registered'"),
            state: ControlOperationState::Registered,
            cancelled: true,
            expired: false,
        },
    ];
    for case in cases {
        let fixture = Fixture::new().await?;
        if let Some(state) = case.projection {
            fixture.project(&[("state", state)]).await?;
        }
        let expected = fixture.expected(case.state);
        let receiving = fixture.receiving()?;
        let baseline = fixture.original.used_bytes();
        if case.cancelled {
            fixture.coordinator.cancel.cancel();
        }
        let now = Instant::now();
        let deadline = if case.expired {
            now.checked_sub(Duration::from_secs(1))
                .ok_or("monotonic deadline")?
        } else {
            now.checked_add(Duration::from_secs(60))
                .ok_or("monotonic deadline")?
        };
        let operation = fixture
            .coordinator
            .wait(fixture.id, deadline, &receiving)
            .await?;
        assert_eq!(operation.state, case.state);
        assert_eq!(
            serde_json::to_value(&*operation)?,
            serde_json::to_value(expected)?
        );
        assert!(operation.target_snapshot.resolution.device_name.len() == 7 * 1024);
        assert!(operation.retained().bytes() > 7 * 1024);
        assert_eq!(
            receiving.bytes(),
            0,
            "successful temporary reads must not accumulate in the caller receipt"
        );
        drop(operation);
        assert_eq!(fixture.original.used_bytes(), baseline);
        drop(receiving);
        fixture.close().await?;
    }
    Ok(())
}

/// Missing data and unused malformed fields precede cancellation/deadline return conditions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_preserves_complete_decode_errors_and_received_missing_diagnostic() -> TestResult {
    let malformed = serde_json::from_str::<Value>("{")
        .err()
        .ok_or("invalid fixture JSON accepted")?;
    for (column, expression, expected) in [
        ("client_request", "'{'", ControlError::Encoding(malformed)),
        (
            "max_json_nodes",
            "0",
            ControlError::InvalidInput("zero persisted control counter".into()),
        ),
    ] {
        let fixture = Fixture::new().await?;
        fixture
            .project(&[(column, expression), ("state", "'registered'")])
            .await?;
        let expected = NGError::from(expected).to_string();
        let receiving = fixture.receiving()?;
        fixture.coordinator.cancel.cancel();
        let deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .ok_or("deadline")?;
        let error = fixture
            .coordinator
            .wait(fixture.id, deadline, &receiving)
            .await
            .err()
            .ok_or("wait skipped complete record decoding")?;
        assert_eq!(error.to_string(), expected);
        assert!(receiving.bytes() > 0);
        drop(error);
        drop(receiving);
        fixture.close().await?;
    }
    let fixture = Fixture::new().await?;
    let receiving = fixture.receiving()?;
    let missing = OperationId::try_from(Uuid::from_u128(999))?;
    assert!(fixture
        .coordinator
        .get(missing, &receiving)
        .await?
        .is_none());
    let error = fixture
        .coordinator
        .wait(missing, Instant::now(), &receiving)
        .await
        .err()
        .ok_or("missing wait succeeded")?;
    assert!(
        matches!(&error, NGError::ConfigurationError(text) if text == "Control operation is missing")
    );
    let original = fixture.original.clone();
    let error = BackingOwner::new(error, receiving.clone());
    let last = receiving.clone();
    drop(receiving);
    fixture.close().await?;
    assert!(original.used_bytes() > ByteBudget::control_bytes()?);
    drop(error);
    assert!(original.used_bytes() > ByteBudget::control_bytes()?);
    drop(last);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

/// Repeated actual reads retire independently and the final value survives its native pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_reads_refuse_recover_and_keep_only_the_live_result_owner() -> TestResult {
    let fixture = Fixture::new().await?;
    let receiving = fixture.receiving()?;
    let baseline = fixture.original.used_bytes();
    let pressure = fixture
        .original
        .reserve(fixture.original.limit() - baseline)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(matches!(
        fixture.coordinator.get(fixture.id, &receiving).await,
        Err(NGError::DataAdmission)
    ));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    for _ in 0..8 {
        let operation = fixture
            .coordinator
            .get(fixture.id, &receiving)
            .await?
            .ok_or("missing read")?;
        assert_eq!(operation.operation_id, fixture.id);
        assert_eq!(receiving.bytes(), 0);
        assert!(fixture.original.used_bytes() >= baseline + operation.retained().bytes());
        drop(operation);
        assert_eq!(
            fixture.original.used_bytes(),
            baseline,
            "discarded poll payload must retire before the next read"
        );
    }
    let operation = fixture
        .coordinator
        .get(fixture.id, &receiving)
        .await?
        .ok_or("missing last read")?;
    let original = fixture.original.clone();
    let retained = operation.retained().bytes();
    let operation = Arc::new(operation);
    let last = Arc::clone(&operation);
    drop(receiving);
    fixture.close().await?;
    assert_eq!(
        serde_json::from_str::<JsonValue>(operation.client_request.text())?["array"]
            .as_array()
            .map(Vec::len),
        Some(128)
    );
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes()? + retained
    );
    drop(operation);
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes()? + retained
    );
    drop(last);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

/// Dropping the sole sender always releases a blocked native callback, including assertion unwinds.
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

/// Abort the real Core wait future while SQLite still holds its actual UUID argument.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborted_wait_keeps_native_arguments_until_reset_and_actual_join() -> TestResult {
    let fixture = Fixture::new().await?;
    let original = fixture.original.clone();
    let baseline = original.used_bytes();
    let receiving = fixture.receiving()?;
    let entered = Arc::new(Notify::new());
    let retired = Arc::new(Notify::new());
    let (sender, receiver) = mpsc::channel();
    let mut release = ReleaseGate(Some(sender));
    {
        let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        let native_entered = Arc::clone(&entered);
        let native_retired = Arc::clone(&retired);
        let mut gate = Some(receiver);
        handle.set_progress_handler(1, move || {
            if let Some(receiver) = gate.take() {
                native_entered.notify_one();
                let _released = receiver.recv();
                native_retired.notify_one();
            }
            true
        });
    }
    let coordinator = Arc::clone(&fixture.coordinator);
    let submitted = receiving.clone();
    let id = fixture.id;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(60))
        .ok_or("deadline")?;
    let mut waiter = tokio::spawn(async move { coordinator.wait(id, deadline, &submitted).await });
    drop(receiving);
    let reached = timeout(DEADLOCK_GUARD, entered.notified()).await;
    waiter.abort();
    let joined = timeout(DEADLOCK_GUARD, &mut waiter).await;
    let cancelled = matches!(&joined, Ok(Err(error)) if error.is_cancelled());
    let needs_join = joined.is_err();
    drop(joined);
    let after_abort = original.used_bytes();
    // Release and collect real completion before any assertion can leave the callback blocked.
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
        let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let _: i64 = sqlx::query_scalar("SELECT count(*) FROM main.control_operation")
            .fetch_one(&mut *connection)
            .await?;
        let mut handle = connection.lock_handle().await?;
        handle.remove_progress_handler();
        Ok::<(), SqlxError>(())
    })
    .await;
    let after_reset = original.used_bytes();
    let closed = timeout(DEADLOCK_GUARD, fixture.close()).await;
    reached?;
    assert!(
        cancelled,
        "the actual waiter must join cancellation while native execution remains gated"
    );
    if let Some(retired) = callback_retired {
        retired?;
    }
    if let Some(joined) = late_join {
        drop(joined?);
    }
    reset??;
    closed??;
    assert!(after_abort >= baseline + id.to_string().len());
    assert_eq!(after_reset, baseline);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

/// A real notification retires the previous snapshot before the next native read begins.
/// One async executor observes completed decode polls; SQLite still runs on its real native thread.
#[tokio::test]
async fn notified_wait_rereads_without_accumulating_the_previous_snapshot() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.project(&[("state", "'registered'")]).await?;
    let receiving = fixture.receiving()?;
    let original = fixture.original.clone();
    let measured = fixture
        .coordinator
        .get(fixture.id, &receiving)
        .await?
        .ok_or("missing probe")?;
    let retained = measured.retained().bytes();
    let expected = serde_json::to_value(&*measured)?;
    drop(measured);
    let baseline = original.used_bytes();
    let coordinator = Arc::clone(&fixture.coordinator);
    let submitted = receiving.clone();
    let id = fixture.id;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(60))
        .ok_or("deadline")?;
    let mut waiter = tokio::spawn(async move { coordinator.wait(id, deadline, &submitted).await });
    let entered = Arc::new(Notify::new());
    let (sender, receiver) = mpsc::channel();
    let mut release = ReleaseGate(Some(sender));
    let mut joined = false;
    let observed: TestResult<_> = async {
        timeout(DEADLOCK_GUARD, async {
            while original.used_bytes() != baseline + retained {
                if waiter.is_finished() {
                    return Err(IoError::other(
                        "registered snapshot left the real wait loop",
                    ));
                }
                task::yield_now().await;
            }
            Ok::<(), IoError>(())
        })
        .await??;
        // Acquiring and locking the sole native connection also orders after the
        // first SELECT's completion. The first complete snapshot is still held.
        {
            let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
            let mut handle = connection.lock_handle().await?;
            if original.used_bytes() != baseline + retained {
                return Err(IoError::other("first complete wait snapshot was not retained").into());
            }
            let native_entered = Arc::clone(&entered);
            let mut gate = Some(receiver);
            handle.set_progress_handler(1, move || {
                if let Some(receiver) = gate.take() {
                    native_entered.notify_one();
                    let _released = receiver.recv();
                }
                true
            });
        }
        fixture.coordinator.changed.notify_waiters();
        timeout(DEADLOCK_GUARD, entered.notified()).await?;
        let during_next_query = original.used_bytes();
        let caller_credit = receiving.bytes();
        // Cancellation must still await this complete SELECT and return that
        // snapshot, rather than the preceding one or a scalar-only shortcut.
        fixture.coordinator.cancel.cancel();
        release.open();
        let result = timeout(DEADLOCK_GUARD, &mut waiter).await;
        joined = result.is_ok();
        Ok((result???, during_next_query, caller_credit))
    }
    .await;
    // Teardown always releases the native gate before cancelling or joining a
    // failed test waiter. No elapsed-time window supplies the ownership oracle.
    release.open();
    fixture.coordinator.cancel.cancel();
    if !joined {
        waiter.abort();
        let cleanup = timeout(DEADLOCK_GUARD, &mut waiter).await;
        if cleanup.is_err() {
            return Err(IoError::new(StdErrorKind::TimedOut, "wait cleanup did not join").into());
        }
    }
    drop(waiter);
    let reset = timeout(DEADLOCK_GUARD, async {
        let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let _: i64 = sqlx::query_scalar("SELECT count(*) FROM main.control_operation")
            .fetch_one(&mut *connection)
            .await?;
        connection.lock_handle().await?.remove_progress_handler();
        Ok::<(), SqlxError>(())
    })
    .await;
    drop(receiving);
    let closed = timeout(DEADLOCK_GUARD, fixture.close()).await;
    reset??;
    closed??;
    let (operation, during_next_query, caller_credit) = observed?;
    assert!(
        during_next_query > baseline,
        "the next native UUID parameter is actually retained"
    );
    assert!(
        during_next_query < baseline + retained,
        "the previous full result must retire before the next SELECT"
    );
    assert_eq!(
        caller_credit, 0,
        "temporary polls must not merge into the long-lived caller receipt"
    );
    assert_eq!(serde_json::to_value(&*operation)?, expected);
    assert_eq!(operation.state, ControlOperationState::Registered);
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes()? + operation.retained().bytes()
    );
    drop(operation);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
