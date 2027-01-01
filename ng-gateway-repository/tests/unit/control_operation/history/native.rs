//! Real native lifetime of the production history-identity SELECT arguments.
//! No operation registration, control API, route, Session, or physical action runs.

use super::{
    fixture::{Fixture, TestResult},
    ControlCapacity, SqliteControlHistoryReader,
};
use mpsc::Sender;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::sqlx;
use sqlx::Error as SqlxError;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

const DEADLOCK_GUARD: Duration = Duration::from_secs(10);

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
async fn history_identity_arguments_survive_waiter_abort_until_actual_native_reset_and_join(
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
        SqliteControlHistoryReader::new(database)
            .retained_identity(&principal, &scope, &identity_key, &limits, &submitted)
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
