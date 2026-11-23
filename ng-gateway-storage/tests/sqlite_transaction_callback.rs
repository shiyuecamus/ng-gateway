//! Intended target: ng-gateway-storage/tests/sqlite_transaction_callback.rs.
//! Pure SQLite/native ownership regression; no route, Session or external database.
//! Reuses existing storage runtime/models/SeaORM/Tokio dependencies only.

use ng_gateway_models::web::input::{RequestInput, RequestOrigin};
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, output::Output, task::TaskSet, ByteBudget},
    allocation::Shared,
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteArguments, SqliteConnectOptions, SqliteOperation, SqlitePoolOptions},
        Arguments, ConnectOptions, Row,
    },
    ActiveModelTrait, DatabaseConnection, DbErr, EntityTrait, RuntimeErr, Set, SqlxSqliteConnector,
    TransactionTrait,
};
use std::{
    error::Error,
    io,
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

mod record {
    use sea_orm::entity::prelude::*;
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "callback_values")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i32,
        pub value: Vec<u8>,
    }
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

/// Keep native storage errors in the same SeaORM Query category.
fn query_error(error: sqlx::Error) -> DbErr {
    DbErr::Query(RuntimeErr::SqlxError(error.into()))
}

/// Own one actual SQLite pool/native thread, independent of tested input credit.
struct Fixture {
    db: DatabaseConnection,
    native: NativeJoinScope,
}
impl Fixture {
    async fn new() -> Result<Self, Box<dyn Error + Send + Sync>> {
        let runtime_storage = ByteBudget::try_new(8 * 1024 * 1024)?;
        let native = NativeJoinScope::new(&Handle::current(), &runtime_storage, 1)?;
        let options = "sqlite::memory:"
            .parse::<SqliteConnectOptions>()?
            .admitted_on(&native)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(DEADLOCK_GUARD)
            .connect_with(options)
            .await?;
        sqlx::query("CREATE TABLE callback_values(id INTEGER PRIMARY KEY,value BLOB NOT NULL)")
            .execute(&pool)
            .await?;
        Ok(Self {
            db: SqlxSqliteConnector::from_sqlx_sqlite_pool(pool),
            native,
        })
    }
    async fn close(self) -> TestResult {
        self.db.close().await?;
        self.native.shutdown().await?;
        Ok(())
    }
}

/// Prove native access and ORM mutations share the same uncommitted connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn original_transaction_sees_orm_and_native_writes_then_rolls_back_or_commits() -> TestResult
{
    let fixture = Fixture::new().await?;
    let transaction = fixture.db.begin().await?;
    record::ActiveModel {
        id: Set(1),
        value: Set(vec![1, 2, 3]),
    }
    .insert(&transaction)
    .await?;
    let from_native = transaction
        .with_sqlite_connection(|connection| {
            Box::pin(async move {
                let row = sqlx::query("SELECT value FROM callback_values WHERE id=1")
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(query_error)?;
                let value = row.try_get::<Vec<u8>, _>("value").map_err(query_error)?;
                sqlx::query("INSERT INTO callback_values(id,value) VALUES(2,x'0405')")
                    .execute(connection)
                    .await
                    .map_err(query_error)?;
                Ok(value)
            })
        })
        .await?;
    let from_orm = record::Entity::find_by_id(2).one(&transaction).await?;
    transaction.rollback().await?;
    let after_rollback = record::Entity::find().all(&fixture.db).await?;

    let transaction = fixture.db.begin().await?;
    transaction
        .with_sqlite_connection(|connection| {
            Box::pin(async move {
                sqlx::query("INSERT INTO callback_values(id,value) VALUES(3,x'06')")
                    .execute(connection)
                    .await
                    .map_err(query_error)?;
                Ok(())
            })
        })
        .await?;
    transaction.commit().await?;
    let after_commit = record::Entity::find().all(&fixture.db).await?;
    fixture.close().await?;
    assert_eq!(from_native, vec![1, 2, 3]);
    assert_eq!(from_orm.map(|row| row.value), Some(vec![4, 5]));
    assert!(after_rollback.is_empty());
    assert_eq!(
        after_commit.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![3]
    );
    Ok(())
}

/// Callback errors leave lifecycle decisions with the existing savepoint owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn original_savepoint_rollback_and_callback_error_preserve_the_outer_transaction(
) -> TestResult {
    let fixture = Fixture::new().await?;
    let outer = fixture.db.begin().await?;
    record::ActiveModel {
        id: Set(1),
        value: Set(vec![0x10]),
    }
    .insert(&outer)
    .await?;
    let inner = outer.begin().await?;
    inner
        .with_sqlite_connection(|connection| {
            Box::pin(async move {
                sqlx::query("UPDATE callback_values SET value=x'20' WHERE id=1")
                    .execute(connection)
                    .await
                    .map_err(query_error)?;
                Ok(())
            })
        })
        .await?;
    let inside = record::Entity::find_by_id(1).one(&inner).await?;
    inner.rollback().await?;
    let restored = record::Entity::find_by_id(1).one(&outer).await?;

    let inner = outer.begin().await?;
    let expected = "native callback intentionally failed after its write";
    let callback_error: Result<(), DbErr> = inner
        .with_sqlite_connection(move |connection| {
            Box::pin(async move {
                sqlx::query("UPDATE callback_values SET value=x'30' WHERE id=1")
                    .execute(connection)
                    .await
                    .map_err(query_error)?;
                Err(DbErr::Custom(expected.into()))
            })
        })
        .await;
    // Returning Err neither commits nor rolls back the caller's live savepoint.
    let after_error = record::Entity::find_by_id(1).one(&inner).await?;
    inner.rollback().await?;
    let after_second_rollback = record::Entity::find_by_id(1).one(&outer).await?;
    let inner = outer.begin().await?;
    inner
        .with_sqlite_connection(|connection| {
            Box::pin(async move {
                sqlx::query("UPDATE callback_values SET value=x'40' WHERE id=1")
                    .execute(connection)
                    .await
                    .map_err(query_error)?;
                Ok(())
            })
        })
        .await?;
    inner.commit().await?;
    let after_savepoint_commit = record::Entity::find_by_id(1).one(&outer).await?;
    outer.commit().await?;
    let persisted = record::Entity::find_by_id(1).one(&fixture.db).await?;
    fixture.close().await?;
    assert_eq!(inside.map(|row| row.value), Some(vec![0x20]));
    assert_eq!(restored.map(|row| row.value), Some(vec![0x10]));
    assert!(matches!(callback_error, Err(DbErr::Custom(message)) if message == expected));
    assert_eq!(after_error.map(|row| row.value), Some(vec![0x30]));
    assert_eq!(after_second_rollback.map(|row| row.value), Some(vec![0x10]));
    assert_eq!(
        after_savepoint_commit.map(|row| row.value),
        Some(vec![0x40])
    );
    assert_eq!(persisted.map(|row| row.value), Some(vec![0x40]));
    Ok(())
}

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

    fn check(&self) -> io::Result<()> {
        Ok(())
    }

    fn output_owner(&self) -> io::Result<Output> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Dropping the sender releases a blocked public SQLite callback on every exit.
struct ReleaseGate(Option<mpsc::Sender<()>>);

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

fn input(original: &ByteBudget) -> io::Result<RequestInput<Vec<u8>>> {
    let origin = Shared::try_new(original, || Origin {
        original: original.clone(),
        received_at: Instant::now(),
    })?;
    let origin = origin.map(|value| value as &dyn RequestOrigin);
    RequestInput::new(origin, || {
        let credit = original
            .reserve(PAYLOAD_CAPACITY)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(PAYLOAD_CAPACITY)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if bytes.capacity() != PAYLOAD_CAPACITY {
            return Err(io::Error::other(
                "fixture vector capacity differs from its receipt",
            ));
        }
        bytes.resize(PAYLOAD_CAPACITY, 0x5a);
        Ok((bytes, credit))
    })
}

/// A public native hook proves the statement owns its parameters before waiter loss.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_callback_task_abort_keeps_arguments_until_native_reset_and_join() -> TestResult {
    let fixture = Fixture::new().await?;
    record::ActiveModel {
        id: Set(1),
        value: Set(vec![0]),
    }
    .insert(&fixture.db)
    .await?;
    let transaction = fixture.db.begin().await?;
    let entered = Arc::new(Notify::new());
    let retired = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = mpsc::channel();
    let mut release = ReleaseGate(Some(release_tx));
    let native_entered = Arc::clone(&entered);
    let native_retired = Arc::clone(&retired);
    let native_calls = Arc::clone(&calls);
    transaction
        .with_sqlite_connection(move |connection| {
            Box::pin(async move {
                let mut handle = connection.lock_handle().await.map_err(query_error)?;
                handle.set_update_hook(move |event| {
                    if event.table == "callback_values"
                        && event.operation == SqliteOperation::Update
                    {
                        native_calls.fetch_add(1, Ordering::AcqRel);
                        native_entered.notify_one();
                        let _released = release_rx.recv();
                        native_retired.notify_one();
                    }
                });
                Ok(())
            })
        })
        .await?;
    let transaction = Arc::new(transaction);
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let input = input(&original)?;
    let context = input.context();
    let tasks_storage = ByteBudget::try_new(2 * 1024 * 1024)?;
    let mut tasks = TaskSet::new(&tasks_storage, 1)?;
    let accepted_transaction = Arc::clone(&transaction);
    tasks.try_spawn_on(&Handle::current(), move || async move {
        input
            .then(move |bytes| async move {
                let mut arguments = SqliteArguments::default();
                arguments
                    .retain_data(context.storage_credit())
                    .map_err(sqlx::Error::Io)
                    .map_err(query_error)?;
                arguments
                    .add(bytes)
                    .map_err(sqlx::Error::Encode)
                    .map_err(query_error)?;
                drop(context);
                accepted_transaction
                    .with_sqlite_connection(move |connection| {
                        Box::pin(async move {
                            sqlx::query_with(
                                "UPDATE callback_values SET value=? WHERE id=1",
                                arguments,
                            )
                            .execute(connection)
                            .await
                            .map_err(query_error)?;
                            Ok(())
                        })
                    })
                    .await
            })
            .await
    })?;

    let reached_native = timeout(DEADLOCK_GUARD, entered.notified()).await;
    tasks.abort_all();
    let actual_task = timeout(DEADLOCK_GUARD, tasks.join_next()).await;
    let task_cancelled = matches!(&actual_task, Ok(Some(Err(error))) if error.is_cancelled());
    drop(actual_task);
    let retained_after_abort = original.used_bytes();
    // Release on every path before propagating any failed setup/ordering evidence.
    release.open();
    let callback_retired = if reached_native.is_ok() {
        Some(timeout(DEADLOCK_GUARD, retired.notified()).await)
    } else {
        None
    };
    let drained = timeout(DEADLOCK_GUARD, tasks.shutdown()).await;
    let registry_closed = tasks.close();

    // A subsequent statement on this exact connection is an ordered barrier after
    // the cancelled ExecuteIter and its bindings have reset; it is not a time window.
    let after_reset = timeout(
        DEADLOCK_GUARD,
        transaction.with_sqlite_connection(|connection| {
            Box::pin(async move {
                let row =
                    sqlx::query("SELECT length(value) AS size FROM callback_values WHERE id=1")
                        .fetch_one(connection)
                        .await
                        .map_err(query_error)?;
                row.try_get::<i64, _>("size").map_err(query_error)
            })
        }),
    )
    .await;
    let credit_after_reset = original.used_bytes();
    let rollback = match Arc::try_unwrap(transaction) {
        Ok(transaction) => Some(timeout(DEADLOCK_GUARD, transaction.rollback()).await),
        Err(transaction) => {
            drop(transaction);
            None
        }
    };
    let after_rollback = timeout(
        DEADLOCK_GUARD,
        record::Entity::find_by_id(1).one(&fixture.db),
    )
    .await;
    let database_closed = timeout(DEADLOCK_GUARD, fixture.db.close()).await;
    let native_joined = timeout(DEADLOCK_GUARD, fixture.native.shutdown()).await;
    let final_input = original.used_bytes();

    reached_native.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "native UPDATE hook was not reached",
        )
    })?;
    assert!(
        task_cancelled,
        "the accepted callback task must actually be cancelled and joined"
    );
    if let Some(result) = callback_retired {
        result
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "native hook did not retire"))?;
    }
    drained
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "accepted registry did not drain"))?;
    registry_closed?;
    let observed_size = after_reset.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "native reset barrier did not finish",
        )
    })??;
    rollback
        .ok_or_else(|| io::Error::other("transaction escaped its cancelled callback task"))?
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "rollback did not finish"))??;
    let restored = after_rollback.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "post-rollback lookup did not finish",
        )
    })??;
    database_closed
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "pool did not close"))??;
    native_joined
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "native scope did not join"))??;
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(
        retained_after_abort >= baseline + PAYLOAD_CAPACITY,
        "native arguments lost their original credit while blocked"
    );
    assert_eq!(observed_size, PAYLOAD_CAPACITY as i64);
    assert_eq!(credit_after_reset, baseline);
    assert_eq!(restored.map(|row| row.value), Some(vec![0]));
    assert_eq!(final_input, baseline);
    Ok(())
}
