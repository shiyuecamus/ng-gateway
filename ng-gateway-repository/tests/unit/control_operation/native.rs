//! Real SQLite coverage of the private audit argument bridge only.
//! No route, authority, Session, registration, or physical protocol case is invoked.

use super::*;
use crate::control_operation;
use mpsc::Sender;
use ng_gateway_runtime::admission::{native::NativeJoinScope, task::TaskSet, ByteBudget};
use sea_orm::{
    sqlx::{
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    ConnectionTrait, DatabaseBackend, DatabaseConnection, SqlxSqliteConnector, Statement,
    TransactionTrait,
};
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use tokio::{
    runtime::{Builder, Handle},
    sync::Notify,
    time::timeout,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const DEADLOCK_GUARD: Duration = Duration::from_secs(10);
const INSERT: &str = "INSERT INTO audit_values(id,note,revision) VALUES(?,?,?)";
const SELECT: &str = "SELECT id,note,revision FROM audit_values ORDER BY id";

/// Native worker and row bookkeeping never share the tested argument-data domain.
struct Fixture {
    db: DatabaseConnection,
    native: NativeJoinScope,
    native_budget: ByteBudget,
    native_scope_bytes: usize,
    rows: ByteBudget,
}

impl Fixture {
    fn run(test: impl AsyncFnOnce(Self) -> TestResult) -> TestResult {
        let native_budget = ByteBudget::try_new(8 * 1024 * 1024)?;
        let baseline = native_budget.used_bytes();
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let result = runtime.block_on(async {
            let fixture = Self::new(runtime.handle(), &native_budget).await?;
            test(fixture).await
        });
        // Pool close drains connections and permits. SQLx's return task can still
        // hold the pool's options after handing back its permit.
        runtime.shutdown_timeout(DEADLOCK_GUARD);
        result?;
        assert_eq!(native_budget.used_bytes(), baseline);
        Ok(())
    }

    async fn new(runtime: &Handle, native_budget: &ByteBudget) -> TestResult<Self> {
        const CAPACITY: usize = 1;
        let native = NativeJoinScope::new(runtime, native_budget, CAPACITY)?;
        let native_scope_bytes = native_budget
            .used_bytes()
            .checked_sub(TaskSet::<StdResult<()>>::storage_bytes(CAPACITY)?)
            .ok_or("native scope receipt is smaller than its admitted registry")?;
        let rows = ByteBudget::try_new(2 * 1024 * 1024)?;
        let options = "sqlite::memory:"
            .parse::<SqliteConnectOptions>()?
            .admitted_on(&native)
            .row_data_budget(&rows)
            .max_value_bytes(512 * 1024)
            .max_result_rows(16)
            .max_result_bytes(1024 * 1024)
            .foreign_keys(true)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(DEADLOCK_GUARD)
            .connect_with(options)
            .await?;
        // This private table exercises an ordinary constraint; boot constraints stay untouched.
        sqlx::query("CREATE TABLE audit_values(id INTEGER PRIMARY KEY CHECK(id>0),note TEXT NOT NULL,revision INTEGER NOT NULL)")
            .execute(&pool)
            .await?;
        Ok(Self {
            db: SqlxSqliteConnector::from_sqlx_sqlite_pool(pool),
            native,
            native_budget: native_budget.clone(),
            native_scope_bytes,
            rows,
        })
    }

    /// Join every native owner before allowing any retained row to outlive the pool.
    async fn retire(self) -> TestResult<ByteBudget> {
        let Self {
            db,
            native,
            native_budget,
            native_scope_bytes,
            rows,
        } = self;
        let closed = db.close().await;
        let joined = native.shutdown().await;
        closed?;
        joined?;
        assert_eq!(native_budget.used_bytes(), native_scope_bytes);
        drop(native);
        Ok(rows)
    }

    async fn close(self) -> TestResult {
        let rows = self.retire().await?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}

#[test]
fn audit_arguments_preserve_transaction_visibility_exec_error_and_reused_bindings() -> TestResult {
    Fixture::run(verify_transaction_audit)
}

async fn verify_transaction_audit(fixture: Fixture) -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let transaction = fixture.db.begin().await?;

    let first_text = "first 审计 value";
    let first_revision = i64::MAX - 7;
    let mut first = AuditArguments::new(&receiving)?;
    first.int(1)?;
    first.text(first_text)?;
    first.long(first_revision)?;
    assert_eq!(first.execute(&transaction, INSERT).await?, 1);

    // The original ORM execution supplies the independent native error classification.
    let expected = transaction
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            INSERT,
            vec![0_i32.into(), "constraint-rejected".into(), (-19_i64).into()],
        ))
        .await
        .err()
        .ok_or("original CHECK constraint did not reject id=0")?;
    let mut invalid = AuditArguments::new(&receiving)?;
    invalid.int(0)?;
    invalid.text("constraint-rejected")?;
    invalid.long(-19)?;
    let actual = invalid
        .execute(&transaction, INSERT)
        .await
        .err()
        .ok_or("audit bridge bypassed the CHECK constraint")?;
    match (&expected, &actual) {
        (
            DbErr::Exec(RuntimeErr::SqlxError(expected)),
            ControlError::Database(DbErr::Exec(RuntimeErr::SqlxError(actual))),
        ) => {
            assert_eq!(actual.to_string(), expected.to_string());
            let expected = expected
                .as_database_error()
                .ok_or("original native DB error absent")?;
            let actual = actual
                .as_database_error()
                .ok_or("audit native DB error absent")?;
            assert!(actual.is_check_violation());
            assert_eq!(actual.code(), expected.code());
        }
        _ => {
            return Err(format!(
                "native Exec error category changed: {actual}; original: {expected}"
            )
            .into())
        }
    }
    drop(actual);
    drop(expected);

    // Reuse the exact same cached SQL after the error with every placeholder changed.
    let second_text = "second independent binding";
    let second_revision = i64::MIN + 9;
    let mut second = AuditArguments::new(&receiving)?;
    second.int(2)?;
    second.text(second_text)?;
    second.long(second_revision)?;
    assert_eq!(second.execute(&transaction, INSERT).await?, 1);
    let visible = transaction
        .with_sqlite_connection(|connection| {
            Box::pin(async move {
                sqlx::query_as::<_, (i32, String, i64)>(SELECT)
                    .fetch_all(connection)
                    .await
                    .map_err(execution)
            })
        })
        .await?;
    assert_eq!(
        visible,
        vec![
            (1, first_text.to_owned(), first_revision),
            (2, second_text.to_owned(), second_revision),
        ]
    );
    drop(visible);
    transaction.rollback().await?;
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_values")
        .fetch_one(fixture.db.get_sqlite_connection_pool())
        .await?;
    assert_eq!(remaining, 0);
    drop(receiving);
    fixture.close().await?;
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Disconnecting the sender releases the real native callback on every exit.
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

#[test]
fn audit_argument_receipt_survives_waiter_abort_until_native_reset_and_join() -> TestResult {
    Fixture::run(verify_aborted_audit)
}

async fn verify_aborted_audit(fixture: Fixture) -> TestResult {
    let transaction = fixture.db.begin().await?;
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let text = "中a".repeat(16 * 1024);
    let copied_bytes = text
        .len()
        .checked_add(size_of::<i32>() + size_of::<i64>())
        .ok_or("fixture argument size overflow")?;
    let mut arguments = AuditArguments::new(&receiving)?;
    arguments.int(1)?;
    arguments.text(&text)?;
    arguments.long(37)?;
    drop(text);
    // Copies are bound to AuditArguments' independent native token, not merged
    // into a caller token which this test could accidentally keep alive.
    assert_eq!(receiving.bytes(), 0);
    drop(receiving);

    let entered = Arc::new(Notify::new());
    let retired = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel();
    let mut release = ReleaseGate(Some(sender));
    let native_entered = Arc::clone(&entered);
    let native_retired = Arc::clone(&retired);
    let native_calls = Arc::clone(&calls);
    transaction
        .with_sqlite_connection(move |connection| {
            Box::pin(async move {
                let mut handle = connection.lock_handle().await.map_err(execution)?;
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
                Ok(())
            })
        })
        .await?;
    let transaction = Arc::new(transaction);
    let executing = Arc::clone(&transaction);
    let mut waiter = tokio::spawn(async move { arguments.execute(&executing, INSERT).await });
    // No SQL is submitted between arming this gate and the actual helper query.
    let reached = timeout(DEADLOCK_GUARD, entered.notified()).await;
    waiter.abort();
    let joined = timeout(DEADLOCK_GUARD, &mut waiter).await;
    let cancelled_before_release = matches!(&joined, Ok(Err(error)) if error.is_cancelled());
    let needs_join = joined.is_err();
    drop(joined);
    let retained_after_abort = original.used_bytes();

    // Release before any assertion or error propagation; timeout is a test deadlock
    // guard, never an introduced production deadline or a timing-based oracle.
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
    // This same-connection statement is an ordered native reset barrier. The
    // interrupted INSERT may or may not have taken effect, so its row count is
    // deliberately not used to infer any cancellation or physical-send result.
    let reset = timeout(
        DEADLOCK_GUARD,
        transaction.with_sqlite_connection(|connection| {
            Box::pin(async move {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_values")
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(execution)?;
                let mut handle = connection.lock_handle().await.map_err(execution)?;
                handle.remove_progress_handler();
                Ok(())
            })
        }),
    )
    .await;
    let after_reset = original.used_bytes();
    let rollback = match Arc::try_unwrap(transaction) {
        Ok(transaction) => Some(timeout(DEADLOCK_GUARD, transaction.rollback()).await),
        Err(transaction) => {
            drop(transaction);
            None
        }
    };
    let closed = timeout(DEADLOCK_GUARD, fixture.close()).await;
    let final_bytes = original.used_bytes();

    reached.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "audit query did not reach native progress gate",
        )
    })?;
    assert!(
        cancelled_before_release,
        "the actual Tokio waiter must abort and join while native SQLite remains gated"
    );
    if let Some(result) = callback_retired {
        result.map_err(|_| {
            IoError::new(StdErrorKind::TimedOut, "native audit gate did not retire")
        })?;
    }
    if let Some(result) = late_join {
        result
            .map_err(|_| {
                IoError::new(
                    StdErrorKind::TimedOut,
                    "audit waiter did not drain after gate release",
                )
            })?
            .err()
            .ok_or("aborted audit waiter unexpectedly completed")?;
    }
    reset.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "audit native reset barrier did not finish",
        )
    })??;
    rollback
        .ok_or("cancelled audit callback retained the transaction")?
        .map_err(|_| {
            IoError::new(
                StdErrorKind::TimedOut,
                "audit transaction rollback did not finish",
            )
        })??;
    closed.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "audit pool/native scope did not close and join",
        )
    })??;
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(
        retained_after_abort >= baseline + copied_bytes,
        "native SQL arguments lost their original credit before their actual reset"
    );
    assert_eq!(after_reset, baseline);
    assert_eq!(final_bytes, baseline);
    Ok(())
}

#[test]
fn audit_read_arguments_survive_waiter_abort_until_native_reset_and_join() -> TestResult {
    Fixture::run(async |fixture| read_arguments_abort(fixture, false, false).await)
}

#[test]
fn audit_all_arguments_survive_waiter_abort_until_native_reset_and_join() -> TestResult {
    Fixture::run(async |fixture| read_arguments_abort(fixture, true, false).await)
}

/// The Driver ORM SQL and arguments remain admitted until their actual native reset after abort.
#[test]
fn owned_sql_arguments_survive_waiter_abort_until_native_reset_and_join() -> TestResult {
    Fixture::run(async |fixture| read_arguments_abort(fixture, false, true).await)
}

/// Both concrete helpers retain actual native bindings through the same gated SQLite reset.
async fn read_arguments_abort(fixture: Fixture, all: bool, owned: bool) -> TestResult {
    let transaction = fixture.db.begin().await?;
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let text = "中a".repeat(16 * 1024);
    let mut copied_bytes = text
        .len()
        .checked_add(size_of::<i32>() + size_of::<i64>())
        .ok_or("fixture argument size overflow")?;
    let owned_sql = if owned {
        const SQL: &str =
            "SELECT id,note,revision FROM audit_values WHERE id=? AND note=? AND revision=?";
        let credit = original.reserve(SQL.len()).ok_or("owned SQL admission")?;
        let mut sql = String::new();
        sql.try_reserve_exact(SQL.len())?;
        sql.push_str(SQL);
        copied_bytes = copied_bytes
            .checked_add(sql.capacity())
            .ok_or("owned SQL count overflow")?;
        Some(BackingOwner::new(sql, credit))
    } else {
        None
    };
    let mut arguments = AuditArguments::new(&receiving)?;
    arguments.int(1)?;
    arguments.text(&text)?;
    arguments.long(37)?;
    drop(text);
    // Copies are bound to AuditArguments' independent native token, not merged
    // into a caller token which this test could accidentally keep alive.
    assert_eq!(receiving.bytes(), 0);
    drop(receiving);

    let entered = Arc::new(Notify::new());
    let retired = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel();
    let mut release = ReleaseGate(Some(sender));
    let native_entered = Arc::clone(&entered);
    let native_retired = Arc::clone(&retired);
    let native_calls = Arc::clone(&calls);
    transaction
        .with_sqlite_connection(move |connection| {
            Box::pin(async move {
                let mut handle = connection.lock_handle().await.map_err(execution)?;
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
                Ok(())
            })
        })
        .await?;
    let transaction = Arc::new(transaction);
    let executing = Arc::clone(&transaction);
    let mut waiter = tokio::spawn(async move {
        const SQL: &str =
            "SELECT id,note,revision FROM audit_values WHERE id=? AND note=? AND revision=?";
        if let Some(sql) = owned_sql {
            arguments.one_owned(&executing, sql).await.map(|_| ())
        } else if all {
            arguments.all(&executing, SQL).await.map(|_| ())
        } else {
            arguments.one(&executing, SQL).await.map(|_| ())
        }
    });
    // No SQL is submitted between arming this gate and the actual helper query.
    let reached = timeout(DEADLOCK_GUARD, entered.notified()).await;
    waiter.abort();
    let joined = timeout(DEADLOCK_GUARD, &mut waiter).await;
    let cancelled_before_release = matches!(&joined, Ok(Err(error)) if error.is_cancelled());
    let needs_join = joined.is_err();
    drop(joined);
    let retained_after_abort = original.used_bytes();

    // Release before any assertion or error propagation; timeout is a test deadlock
    // guard, never an introduced production deadline or a timing-based oracle.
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
    // This same-connection statement is an ordered native reset barrier. The
    // interrupted SELECT has no write effect. Its row count is deliberately
    // not used to infer cancellation or any physical-send result.
    let reset = timeout(
        DEADLOCK_GUARD,
        transaction.with_sqlite_connection(|connection| {
            Box::pin(async move {
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_values")
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(execution)?;
                let mut handle = connection.lock_handle().await.map_err(execution)?;
                handle.remove_progress_handler();
                Ok(())
            })
        }),
    )
    .await;
    let after_reset = original.used_bytes();
    let rollback = match Arc::try_unwrap(transaction) {
        Ok(transaction) => Some(timeout(DEADLOCK_GUARD, transaction.rollback()).await),
        Err(transaction) => {
            drop(transaction);
            None
        }
    };
    let closed = timeout(DEADLOCK_GUARD, fixture.close()).await;
    let final_bytes = original.used_bytes();

    reached.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "audit query did not reach native progress gate",
        )
    })?;
    assert!(
        cancelled_before_release,
        "the actual Tokio waiter must abort and join while native SQLite remains gated"
    );
    if let Some(result) = callback_retired {
        result.map_err(|_| {
            IoError::new(StdErrorKind::TimedOut, "native audit gate did not retire")
        })?;
    }
    if let Some(result) = late_join {
        result
            .map_err(|_| {
                IoError::new(
                    StdErrorKind::TimedOut,
                    "audit waiter did not drain after gate release",
                )
            })?
            .err()
            .ok_or("aborted audit waiter unexpectedly completed")?;
    }
    reset.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "audit native reset barrier did not finish",
        )
    })??;
    rollback
        .ok_or("cancelled audit callback retained the transaction")?
        .map_err(|_| {
            IoError::new(
                StdErrorKind::TimedOut,
                "audit transaction rollback did not finish",
            )
        })??;
    closed.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "audit pool/native scope did not close and join",
        )
    })??;
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(
        retained_after_abort >= baseline + copied_bytes,
        "native SQL arguments lost their original credit before their actual reset"
    );
    assert_eq!(after_reset, baseline);
    assert_eq!(final_bytes, baseline);
    Ok(())
}

/// Native all-row reads keep original query errors and row order without invoking a business writer.
#[test]
fn audit_all_reads_preserve_rows_and_original_query_error() -> TestResult {
    Fixture::run(verify_read_error)
}

async fn verify_read_error(fixture: Fixture) -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let receipt = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let transaction = fixture.db.begin().await?;
    let mut args = AuditArguments::new(&receipt)?;
    args.text("second")?;
    args.text("first")?;
    let rows=args.all(&transaction,"SELECT ? AS note,2 AS revision UNION ALL SELECT ? AS note,1 AS revision ORDER BY revision").await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].try_get::<String>("", "note")?, "first");
    assert_eq!(rows[1].try_get::<String>("", "note")?, "second");
    assert_eq!(receipt.bytes(), 0);
    drop(rows);
    assert_eq!(original.used_bytes(), stable);
    let expected = transaction
        .query_all_raw(control_operation::statement(
            "SELECT 1 AS value; SELECT missing_column FROM audit_values",
            vec![],
        ))
        .await
        .err()
        .ok_or("native query accepted missing column")?;
    let actual = AuditArguments::new(&receipt)?
        .all(
            &transaction,
            "SELECT 1 AS value; SELECT missing_column FROM audit_values",
        )
        .await
        .err()
        .ok_or("received query accepted missing column")?;
    match actual {
        ControlError::Database(actual) => {
            assert_eq!(mem::discriminant(&actual), mem::discriminant(&expected));
            assert_eq!(actual.to_string(), expected.to_string());
        }
        other => return Err(IoError::other(format!("query error changed: {other}")).into()),
    }
    transaction.rollback().await?;
    fixture.close().await?;
    Ok(())
}

/// Array refusal must drain actual work; native rows and their paid array can outlive the pool.
#[test]
fn audit_all_array_refusal_recovers_and_rows_retain_native_and_array_backing() -> TestResult {
    Fixture::run(verify_retained_row_array)
}

async fn verify_retained_row_array(fixture: Fixture) -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let transaction = fixture.db.begin().await?;
    let mut args = AuditArguments::new(&receipt)?;
    args.text(&"x".repeat(64 * 1024))?;
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        args.all(&transaction, "SELECT ? AS note").await,
        Err(ControlError::ReceivingCapacity)
    ));
    drop(occupied);
    assert_eq!(original.used_bytes(), stable);
    let mut args = AuditArguments::new(&receipt)?;
    args.text(&"y".repeat(64 * 1024))?;
    let rows = args.all(&transaction, "SELECT ? AS note").await?;
    assert_eq!(receipt.bytes(), 0);
    drop(receipt);
    transaction.rollback().await?;
    let row_budget = fixture.retire().await?;
    assert!(row_budget.used_bytes() > ByteBudget::control_bytes()?);
    assert!(original.used_bytes() > baseline);
    assert_eq!(rows[0].try_get::<String>("", "note")?.len(), 64 * 1024);
    drop(rows);
    assert_eq!(row_budget.used_bytes(), ByteBudget::control_bytes()?);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
