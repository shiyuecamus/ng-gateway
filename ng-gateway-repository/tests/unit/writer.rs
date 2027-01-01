//! Real SQLite transactions establish queue ownership and the unknown-commit fence.

use super::*;
use crate::registration_database;
use ng_gateway_domain::error::{storage::StorageError, NGError, NGResult};
use ng_gateway_runtime::admission::native::NativeJoinScope;
use ng_gateway_storage::writer_identity;
use oneshot::{Receiver, Sender};
#[cfg(unix)]
use sea_orm::RuntimeErr;
use sea_orm::{
    sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DbErr, SqlxSqliteConnector,
    Statement, TransactionTrait,
};
#[cfg(unix)]
use std::{env, process::Command};
use std::{error::Error, io::ErrorKind as StdErrorKind, path::Path, sync::mpsc, thread};
use tempfile::tempdir;
use tokio::{
    runtime::Handle,
    time::{self, timeout, Duration, Instant as TimeInstant},
};

struct Insert {
    key: i32,
    hold: Option<(Sender<()>, Receiver<()>)>,
}

#[async_trait]
impl WriteCommand for Insert {
    type Output = ();
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let transaction = db.begin().await.map_err(StorageError::database)?;
        if let Some((entered, release)) = self.hold {
            entered.send(()).map_err(|_| NGError::ServiceUnavailable)?;
            release.await.map_err(|_| NGError::ServiceUnavailable)?;
        }
        let written = transaction
            .execute_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "INSERT INTO written(id) VALUES (?)",
                [self.key.into()],
            ))
            .await
            .map(|_| ())
            .map_err(StorageError::database);
        commit
            .conclude(transaction, written)
            .await
            .map_err(Into::into)
    }
}

fn admission(class: WriteClass) -> WriteAdmission {
    WriteAdmission {
        class,
        bytes: 64,
        work: 1,
        deadline: None,
    }
}

async fn connection(path: &Path, mode: &str) -> Result<DatabaseConnection, DbErr> {
    let mut options = ConnectOptions::new(format!("sqlite:{}?mode={mode}", path.display()));
    options.max_connections(1);
    Database::connect(options).await
}

#[tokio::test]
async fn deferred_feedback_reserves_a_real_job_without_consuming_the_emergency_lane(
) -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("deferred-feedback.db");
    let db = connection(&path, "rwc").await?;
    db.execute_unprepared("CREATE TABLE gateway_writer_witness(singleton INTEGER PRIMARY KEY,receipt BLOB); INSERT INTO gateway_writer_witness VALUES(1,NULL); CREATE TABLE written(id INTEGER PRIMARY KEY)").await?;
    let read = connection(&path, "ro").await?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let writer = SqliteWriter::start(
        db,
        read.clone(),
        SqliteWriterSettings {
            max_commands: 2,
            completion_commands: 1,
            ..SqliteWriterSettings::default()
        },
        &original,
    )?;
    let before = original.used_bytes();
    let prepared = writer.reserve_completion(64, 1, || Ok(Insert { key: 7, hold: None }))?;
    assert!(original.used_bytes() > before);
    assert!(matches!(
        writer.reserve_completion(64, 1, || Ok(Insert { key: 8, hold: None })),
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::Capacity
        )))
    ));
    // The held feedback slot has not enqueued work or acquired SQL.
    timeout(
        Duration::from_secs(2),
        writer.submit(admission(WriteClass::Completion), || {
            Ok(Insert { key: 1, hold: None })
        }),
    )
    .await??;
    assert!(read
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM written WHERE id=7"
        ))
        .await?
        .is_none());
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure")?;
    timeout(Duration::from_secs(2), prepared.enqueue()).await??;
    drop(pressure);
    let unused = writer.reserve_completion(64, 1, || Ok(Insert { key: 9, hold: None }))?;
    drop(unused);
    timeout(Duration::from_secs(2), writer.shutdown()).await??;
    let observed = read
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id FROM written ORDER BY id",
        ))
        .await?;
    assert_eq!(
        observed
            .iter()
            .map(|r| r.try_get_by_index::<i32>(0))
            .collect::<Result<Vec<_>, _>>()?,
        [1, 7]
    );
    read.close().await?;
    Ok(())
}

#[tokio::test]
async fn departed_waiter_keeps_its_write_and_completion_can_use_reserved_capacity(
) -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("writer.db");
    let db = connection(&path, "rwc").await?;
    db.execute_unprepared("CREATE TABLE gateway_writer_witness(singleton INTEGER PRIMARY KEY,receipt BLOB); INSERT INTO gateway_writer_witness VALUES(1,NULL); CREATE TABLE written(id INTEGER PRIMARY KEY)").await?;
    let read = connection(&path, "ro").await?;
    assert!(read
        .execute_unprepared("INSERT INTO written VALUES(99)")
        .await
        .is_err());
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let writer = SqliteWriter::start(
        db,
        read.clone(),
        SqliteWriterSettings {
            max_commands: 2,
            completion_commands: 1,
            ..SqliteWriterSettings::default()
        },
        &original,
    )?;
    writer
        .check_responsive(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    let (entered, ready) = oneshot::channel();
    let (release, held) = oneshot::channel();
    let run = Arc::clone(&writer);
    let waiter = tokio::spawn(async move {
        run.submit(admission(WriteClass::Application), || {
            Ok(Insert {
                key: 1,
                hold: Some((entered, held)),
            })
        })
        .await
    });
    timeout(Duration::from_secs(5), ready).await??;
    let blocked = writer
        .check_responsive(TimeInstant::now() + Duration::from_millis(25))
        .await;
    assert!(blocked.is_err_and(|cause| cause.kind() == StdErrorKind::TimedOut));
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    let refused = writer
        .submit(admission(WriteClass::Application), || {
            Ok(Insert {
                key: 99,
                hold: None,
            })
        })
        .await;
    assert!(matches!(
        refused,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::Capacity
        )))
    ));
    let completion = writer.submit(admission(WriteClass::Completion), || {
        Ok(Insert { key: 2, hold: None })
    });
    tokio::pin!(completion);
    assert!(completion.as_mut().now_or_never().is_none());
    release
        .send(())
        .map_err(|_| "original database owner disappeared")?;
    timeout(Duration::from_secs(5), completion).await??;
    writer
        .check_responsive(TimeInstant::now() + Duration::from_secs(2))
        .await?;
    writer.shutdown().await?;
    let count = read
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) FROM written",
        ))
        .await?
        .ok_or("missing count")?;
    assert_eq!(count.try_get_by_index::<i64>(0)?, 2);
    read.close().await?;
    Ok(())
}

/// A northward extension write can expire in the shared writer while another command still owns SQL.
#[tokio::test]
async fn queued_extension_write_expires_without_late_mutation() -> Result<(), Box<dyn Error>> {
    let fixture = registration_database::database().await?;
    let db = fixture.connection();
    db.execute_unprepared("CREATE TABLE written(id INTEGER PRIMARY KEY)")
        .await?;
    let (entered, executing) = oneshot::channel();
    let (release, held) = oneshot::channel();
    let running = fixture
        .installed
        .writer
        .submit(admission(WriteClass::Control), || {
            Ok(Insert {
                key: 1,
                hold: Some((entered, held)),
            })
        });
    tokio::pin!(running);
    assert!(running.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(2), executing).await??;
    let store = fixture.installed.app_extensions();
    let deadline = Instant::now() + Duration::from_millis(200);
    let waiting = store.upsert(1, "expired".into(), serde_json::json!(7), deadline);
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());
    time::sleep_until(deadline.into()).await;
    assert!(!store.exists(1, "expired").await?);
    release
        .send(())
        .map_err(|_| "the original SQL owner was lost")?;
    timeout(Duration::from_secs(2), running).await??;
    assert!(matches!(
        timeout(Duration::from_secs(2), waiting).await?,
        Err(StorageError::Writer(WriterError::Expired))
    ));
    assert!(!store.exists(1, "expired").await?);
    let written = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id FROM written",
        ))
        .await?
        .ok_or("first command did not commit")?;
    assert_eq!(written.try_get_by_index::<i32>(0)?, 1);
    db.close().await?;
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn failed_commit_without_confirming_receipt_prevents_successor_from_overwriting_evidence(
) -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("ambiguous.db");
    let db = connection(&path, "rwc").await?;
    db.execute_unprepared("PRAGMA foreign_keys=ON; CREATE TABLE gateway_writer_witness(singleton INTEGER PRIMARY KEY,receipt BLOB); INSERT INTO gateway_writer_witness VALUES(1,NULL); CREATE TABLE parent(id INTEGER PRIMARY KEY); CREATE TABLE written(id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)").await?;
    let read = connection(&path, "ro").await?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let writer = SqliteWriter::start(db, read.clone(), SqliteWriterSettings::default(), &original)?;
    let failure = writer
        .submit(admission(WriteClass::Control), || {
            Ok(Insert { key: 7, hold: None })
        })
        .await;
    assert!(matches!(
        failure,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::CommitUnknown { .. }
        )))
    ));
    assert!(matches!(
        writer
            .submit(admission(WriteClass::Completion), || Ok(Insert {
                key: 8,
                hold: None
            }))
            .await,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::Unavailable
        )))
    ));
    assert!(writer.shutdown().await.is_err());
    let row = read
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT receipt, (SELECT count(*) FROM written) FROM gateway_writer_witness",
        ))
        .await?
        .ok_or("witness missing")?;
    assert!(row.try_get_by_index::<Option<Vec<u8>>>(0)?.is_none());
    assert_eq!(row.try_get_by_index::<i64>(1)?, 0);
    read.close().await?;
    Ok(())
}

/// A true first stop may precede the publish step of a previously reserved job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_between_reservation_and_enqueue_waits_for_original_job_even_if_stop_waiter_leaves(
) -> Result<(), Box<dyn Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("late.db");
    let db = connection(&path, "rwc").await?;
    db.execute_unprepared("CREATE TABLE gateway_writer_witness(singleton INTEGER PRIMARY KEY,receipt BLOB); INSERT INTO gateway_writer_witness VALUES(1,NULL); CREATE TABLE written(id INTEGER PRIMARY KEY)").await?;
    let read = connection(&path, "ro").await?;
    let budget = ByteBudget::try_new(8 * 1024 * 1024)?;
    let writer = SqliteWriter::start(db, read.clone(), Default::default(), &budget)?;
    let submitting = Arc::clone(&writer);
    let handle = Handle::current();
    let (entered, reserved) = oneshot::channel();
    let (release, gate) = mpsc::channel();
    let submitter = thread::spawn(move || {
        handle.block_on(submitting.submit(admission(WriteClass::Control), || {
            entered.send(()).map_err(|_| NGError::ServiceUnavailable)?;
            gate.recv().map_err(|_| NGError::ServiceUnavailable)?;
            Ok(Insert {
                key: 42,
                hold: None,
            })
        }))
    });
    timeout(Duration::from_secs(5), reserved).await??;
    let mut first_stop = Box::pin(writer.shutdown());
    assert!(first_stop.as_mut().now_or_never().is_none());
    assert!(matches!(
        writer
            .submit(admission(WriteClass::Application), || Ok(Insert {
                key: 43,
                hold: None
            }))
            .await,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::Unavailable
        )))
    ));
    drop(first_stop);
    release.send(())?;
    timeout(Duration::from_secs(5), writer.shutdown()).await??;
    submitter.join().map_err(|_| "submitter panicked")??;
    let row = read
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id FROM written",
        ))
        .await?
        .ok_or("reserved command was abandoned")?;
    assert_eq!(row.try_get_by_index::<i32>(0)?, 42);
    read.close().await?;
    Ok(())
}

struct LostCommitReply;
#[async_trait]
impl WriteCommand for LostCommitReply {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let nonce = tx
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                writer_identity::SELECT,
            ))
            .await
            .map_err(StorageError::database)?
            .ok_or(NGError::ServiceUnavailable)?
            .try_get_by_index::<Option<String>>(0)
            .map_err(StorageError::database)?;
        tx.execute_unprepared("INSERT INTO written VALUES(1)")
            .await
            .map_err(StorageError::database)?;
        tx.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE gateway_writer_witness SET receipt=? WHERE singleton=1",
            [commit.receipt_id().as_bytes().as_slice().into()],
        ))
        .await
        .map_err(StorageError::database)?;
        tx.commit().await.map_err(StorageError::database)?;
        // Discard a real successful native response, leaving only the durable witness to prove it.
        commit
            .resolve(
                nonce,
                DbErr::Custom("transport discarded commit response".into()),
            )
            .await?;
        Ok(())
    }
}

#[tokio::test]
async fn discarded_successful_commit_response_is_read_back_on_an_independent_connection_before_next_write(
) -> Result<(), Box<dyn Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("positive.db");
    let budget = ByteBudget::try_new(8 * 1024 * 1024)?;
    let scope = NativeJoinScope::new(&Handle::current(), &budget, 2)?;
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .admitted_on(&scope);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(|connection, _| Box::pin(writer_identity::install(connection)))
        .connect_with(options)
        .await?;
    let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
    db.execute_unprepared("CREATE TABLE gateway_writer_witness(singleton INTEGER PRIMARY KEY,receipt BLOB);INSERT INTO gateway_writer_witness VALUES(1,NULL);CREATE TABLE written(id INTEGER PRIMARY KEY)").await?;
    let read = connection(&path, "ro").await?;
    let writer = SqliteWriter::start(db, read.clone(), Default::default(), &budget)?;
    writer
        .submit(admission(WriteClass::Control), || Ok(LostCommitReply))
        .await?;
    writer
        .submit(admission(WriteClass::Completion), || {
            Ok(Insert { key: 2, hold: None })
        })
        .await?;
    writer.shutdown().await?;
    scope.shutdown().await?;
    let row = read
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) FROM written",
        ))
        .await?
        .ok_or("missing verification")?;
    assert_eq!(row.try_get_by_index::<i64>(0)?, 2);
    read.close().await?;
    Ok(())
}

#[cfg(unix)]
struct LargeBlob;

#[cfg(unix)]
#[async_trait]
impl WriteCommand for LargeBlob {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let write = tx
            .execute_unprepared("INSERT INTO data VALUES(zeroblob(262144))")
            .await
            .map(|_| ())
            .map_err(StorageError::database);
        commit.conclude(tx, write).await.map_err(Into::into)
    }
}

/// Limit only the disposable subprocess's actual OS file writes and inspect the real native failure.
#[cfg(unix)]
#[tokio::test]
async fn physical_io_failure_retains_cause_and_prevents_partial_business_publication(
) -> Result<(), Box<dyn Error>> {
    const CHILD: &str = "NG_TEST_SQLITE_FSIZE_CHILD";
    if env::var_os(CHILD).is_none() {
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                "trap '' XFSZ && ulimit -f 64 && exec \"$@\"",
                "sqlite-io-fixture",
            ])
            .arg(env::current_exe()?)
            .args([
                "physical_io_failure_retains_cause_and_prevents_partial_business_publication",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()?;
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        return Ok(());
    }
    let dir = tempdir()?;
    let path = dir.path().join("native-io.db");
    let budget = ByteBudget::try_new(8 * 1024 * 1024)?;
    let scope = NativeJoinScope::new(&Handle::current(), &budget, 2)?;
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .admitted_on(&scope);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(|connection, _| Box::pin(writer_identity::install(connection)))
        .connect_with(options)
        .await?;
    let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
    db.execute_unprepared("PRAGMA journal_mode=DELETE;PRAGMA synchronous=EXTRA;CREATE TABLE gateway_writer_witness(singleton INTEGER PRIMARY KEY,receipt BLOB); INSERT INTO gateway_writer_witness VALUES(1,NULL); CREATE TABLE data(value BLOB); CREATE TABLE written(id INTEGER PRIMARY KEY); INSERT INTO written VALUES(1)").await?;
    let read = connection(&path, "ro").await?;
    let writer = SqliteWriter::start(db, read.clone(), Default::default(), &budget)?;
    let failure = writer
        .submit(admission(WriteClass::Application), || Ok(LargeBlob))
        .await
        .expect_err("the OS file-size limit must reject the business transaction");
    let NGError::StorageError(StorageError::Writer(WriterError::RolledBack {
        operation_id,
        cause,
    })) = &failure
    else {
        return Err(failure.into());
    };
    assert!(!operation_id.is_nil());
    let native = cause
        .downcast_ref::<DbErr>()
        .and_then(|error| match error {
            DbErr::Query(RuntimeErr::SqlxError(error))
            | DbErr::Exec(RuntimeErr::SqlxError(error)) => error.as_database_error(),
            _ => None,
        })
        .and_then(|error| error.code())
        .and_then(|code| code.parse::<i32>().ok());
    assert!(
        native.is_some_and(|code| code & 255 == 10),
        "expected native SQLITE_IOERR: {failure:?}"
    );
    let row = read.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite, "SELECT (SELECT COUNT(*) FROM data),(SELECT COUNT(*) FROM written),receipt FROM gateway_writer_witness")).await?.ok_or("no witness")?;
    assert_eq!(row.try_get_by_index::<i64>(0)?, 0);
    assert_eq!(row.try_get_by_index::<i64>(1)?, 1);
    assert!(row.try_get_by_index::<Option<Vec<u8>>>(2)?.is_none());
    writer.shutdown().await?;
    scope.shutdown().await?;
    read.close().await?;
    Ok(())
}
