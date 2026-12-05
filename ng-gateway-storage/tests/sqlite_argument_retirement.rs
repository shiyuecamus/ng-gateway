//! Intended integration target: `ng-gateway-storage/tests/sqlite_argument_retirement.rs`.
//!
//! Uses the existing models/runtime/SeaORM/Tokio dependencies, with SQLx through
//! SeaORM's public re-export. No futures-util dependency, production hook, unsafe
//! code, allocator instrumentation, or elapsed-time ordering assertion is needed.
//! Requires `SqliteArguments::retain_data(&Shared<DataLease>)` and Source129's
//! native completion owner. The request and worker budgets are deliberately
//! distinct real domains so worker bookkeeping cannot mask released input credit.

use mpsc::Sender;
use ng_gateway_domain::web::input::{RequestInput, RequestOrigin};
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, output::Output, task::TaskSet, ByteBudget},
    allocation::Shared,
};
use sea_orm::sqlx::{
    self,
    sqlite::{SqliteArguments, SqliteConnectOptions, SqliteOperation},
    Arguments, ConnectOptions, Connection,
};
use sqlx::Error as SqlxError;
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Notify, time::timeout};

const DEADLOCK_GUARD: Duration = Duration::from_secs(10);
const PAYLOAD_CAPACITY: usize = 256 * 1024;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[derive(Debug)]
struct Origin {
    original: ByteBudget,
    received_at: Instant,
}

impl RequestOrigin for Origin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }

    fn received_at(&self) -> Instant {
        self.received_at
    }

    fn deadline(&self) -> Option<Instant> {
        None
    }

    fn check(&self) -> StdResult<()> {
        Ok(())
    }

    fn output_owner(&self) -> StdResult<Output> {
        Err(StdErrorKind::Unsupported.into())
    }
}

/// Dropping the sender releases a blocked public SQLite callback on every exit.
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

fn input(original: &ByteBudget) -> StdResult<RequestInput<Vec<u8>>> {
    let origin = Shared::try_new(original, || Origin {
        original: original.clone(),
        received_at: Instant::now(),
    })?;
    let origin = origin.map(|value| value as &dyn RequestOrigin);
    RequestInput::new(origin, || {
        let credit = original
            .reserve(PAYLOAD_CAPACITY)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(PAYLOAD_CAPACITY)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if bytes.capacity() != PAYLOAD_CAPACITY {
            return Err(IoError::other(
                "fixture vector capacity differs from its receipt",
            ));
        }
        bytes.resize(PAYLOAD_CAPACITY, 0x5a);
        Ok((bytes, credit))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_task_abort_keeps_input_credit_with_the_native_sql_arguments() -> TestResult {
    let runtime_storage = ByteBudget::try_new(4 * 1024 * 1024)?;
    let original_input = ByteBudget::try_new(2 * 1024 * 1024)?;
    let input_baseline = original_input.used_bytes();
    let native = NativeJoinScope::new(&Handle::current(), &runtime_storage, 1)?;
    let options = "sqlite::memory:"
        .parse::<SqliteConnectOptions>()?
        .admitted_on(&native)
        .disable_statement_logging();
    let mut connection = options.connect().await?;
    sqlx::query("CREATE TABLE owned_payload(id INTEGER PRIMARY KEY, value BLOB NOT NULL)")
        .execute(&mut connection)
        .await?;
    sqlx::query("INSERT INTO owned_payload(id,value) VALUES(1,x'00')")
        .execute(&mut connection)
        .await?;

    let entered = Arc::new(Notify::new());
    let callback_retired = Arc::new(Notify::new());
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = mpsc::channel();
    let mut release = ReleaseGate(Some(release_tx));
    let native_entered = Arc::clone(&entered);
    let native_retired = Arc::clone(&callback_retired);
    let native_hook_calls = Arc::clone(&hook_calls);
    {
        let mut handle = connection.lock_handle().await?;
        handle.set_update_hook(move |event| {
            if event.table == "owned_payload" && event.operation == SqliteOperation::Update {
                native_hook_calls.fetch_add(1, Ordering::AcqRel);
                native_entered.notify_one();
                // The actual statement has bound the BLOB, and ExecuteIter owns
                // its original arguments while this public callback is blocked.
                let _released = release_rx.recv();
                native_retired.notify_one();
            }
        });
    }

    let input = input(&original_input)?;
    let context = input.context();
    let mut accepted = TaskSet::new(&runtime_storage, 1)?;
    accepted.try_spawn_on(&Handle::current(), move || async move {
        input
            .then(move |bytes| async move {
                let mut arguments = SqliteArguments::default();
                arguments
                    .retain_data(context.storage_credit())
                    .map_err(SqlxError::Io)?;
                Arguments::add(&mut arguments, bytes).map_err(SqlxError::Encode)?;
                // No independent HTTP/context alias is deliberately kept outside
                // the accepted future or the actual parameter owner.
                drop(context);
                let operation =
                    sqlx::query_with("UPDATE owned_payload SET value=? WHERE id=1", arguments)
                        .execute(&mut connection)
                        .await;
                let close = connection.close().await;
                operation?;
                close?;
                Ok::<(), SqlxError>(())
            })
            .await
    })?;

    // The deadline is only a deadlock guard. The native update callback is the
    // actual ordering witness; no scheduling delay is used to infer acceptance.
    let reached_native = timeout(DEADLOCK_GUARD, entered.notified()).await;
    accepted.abort_all();
    let actual_task = timeout(DEADLOCK_GUARD, accepted.join_next()).await;
    // Joining the cancelled task proves its RequestInput::then frame and outer
    // credit aliases were destroyed. The still-blocked native parameters must
    // now be the remaining original input owner.
    let retained_after_abort = original_input.used_bytes();

    // Release and collect all real work before any assertion/error propagation.
    release.open();
    let callback_finished = if reached_native.is_ok() {
        Some(timeout(DEADLOCK_GUARD, callback_retired.notified()).await)
    } else {
        None
    };
    let native_finished = timeout(DEADLOCK_GUARD, native.shutdown()).await;
    let tasks_finished = timeout(DEADLOCK_GUARD, accepted.shutdown()).await;
    let registry_closed = accepted.close();
    let final_input = original_input.used_bytes();

    reached_native.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "UPDATE never reached its native callback",
        )
    })?;
    match actual_task {
        Ok(Some(Err(error))) if error.is_cancelled() => {}
        Ok(Some(Err(error))) => return Err(error.into()),
        _ => {
            return Err(
                IoError::other("the actual accepted task was not observed cancelled").into(),
            )
        }
    }
    if let Some(result) = callback_finished {
        result
            .map_err(|_| IoError::new(StdErrorKind::TimedOut, "UPDATE callback did not retire"))?;
    }
    native_finished.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "actual SQLite native scope did not join",
        )
    })??;
    tasks_finished.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "accepted task registry did not drain",
        )
    })?;
    registry_closed?;
    assert_eq!(hook_calls.load(Ordering::Acquire), 1);
    assert!(
        retained_after_abort >= input_baseline + PAYLOAD_CAPACITY,
        "real native arguments outlived their input credit: baseline={input_baseline}, retained={retained_after_abort}"
    );
    assert_eq!(final_input, input_baseline);
    Ok(())
}
