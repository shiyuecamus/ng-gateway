use crate::{installation::InstallationLock, writer_identity};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    lifecycle::installation::DatabaseOpen,
    settings::Sqlite,
};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous},
        ConnectOptions, Connection,
    },
    DatabaseConnection, SqlxSqliteConnector,
};
use sqlx::Error as SqlxError;
use std::{
    fs, future::poll_fn, io::ErrorKind as StdErrorKind, path::Path, sync::Arc, task::Poll,
    time::Duration,
};
use tokio::fs::OpenOptions;
use tracing::{info, instrument, log::LevelFilter};

/// Open SQLite with durability verified on every physical pool connection.
#[instrument(name = "init_sqlite_db", skip_all)]
pub(crate) async fn init_db(
    config: &Sqlite,
    native: &NativeJoinScope,
    row_data: &ByteBudget,
    access: DatabaseOpen,
) -> NGResult<(DatabaseConnection, Option<Arc<InstallationLock>>)> {
    config.validate()?;
    let configured = config.database_file();
    if !configured.is_absolute() {
        return Err(NGError::ConfigurationError(
            "SQLite storage requires an installation-resolved database path".into(),
        ));
    }
    let installation = match access {
        DatabaseOpen::Client => None,
        DatabaseOpen::Run(_) | DatabaseOpen::InitializeEmpty(_) => {
            Some(Arc::new(InstallationLock::acquire(&configured)?))
        }
    };
    if let Some(lock) = &installation {
        native.retain_until_joined(Arc::<InstallationLock>::clone(lock))?;
    }
    let path = match &installation {
        Some(installation) => installation.path.clone(),
        None => fs::canonicalize(&configured)?,
    };
    info!(path = %path.display(), "Opening SQLite with verified DELETE journal and EXTRA synchronization");
    if matches!(access, DatabaseOpen::InitializeEmpty(_)) {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await
        {
            Ok(file) => drop(file),
            Err(error) if error.kind() == StdErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .read_only(access == DatabaseOpen::Client);
    let physical_limit = if access == DatabaseOpen::Client {
        config.max_read_connections
    } else {
        1
    };
    let database = connect_database(
        options,
        config,
        physical_limit,
        access != DatabaseOpen::Client,
        native,
        row_data,
    )
    .await?;
    Ok((database, installation))
}

/// Create physically separate readers under the same native and row-data ceilings.
pub(crate) async fn open_read_pool(
    config: &Sqlite,
    path: &Path,
    native: &NativeJoinScope,
    row_data: &ByteBudget,
) -> NGResult<DatabaseConnection> {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    connect_database(
        options,
        config,
        config.max_read_connections,
        false,
        native,
        row_data,
    )
    .await
}

async fn connect_database(
    options: SqliteConnectOptions,
    config: &Sqlite,
    physical_limit: u32,
    identify_writer: bool,
    native: &NativeJoinScope,
    row_data: &ByteBudget,
) -> NGResult<DatabaseConnection> {
    config.validate()?;
    let options = options
        .admitted_on(native)
        .max_value_bytes(config.max_value_bytes)
        .max_result_rows(config.max_result_rows)
        .max_result_bytes(config.max_result_bytes)
        .row_data_budget(row_data)
        .synchronous(SqliteSynchronous::Extra)
        .foreign_keys(true)
        .busy_timeout(Duration::from_millis(config.timeout));
    let options = if cfg!(debug_assertions) {
        options.log_statements(LevelFilter::Info)
    } else {
        options.disable_statement_logging()
    };
    let pool = SqlitePoolOptions::new()
        .max_connections(physical_limit)
        .acquire_timeout(Duration::from_millis(config.timeout))
        .idle_timeout(Duration::from_millis(config.idle_timeout))
        .max_lifetime(Duration::from_millis(config.max_lifetime))
        .after_release(|connection, _| {
            if connection.is_in_transaction() {
                Box::pin(async move {
                    // A rollback queued on drop precedes this ping. A session whose
                    // tracked transaction survives both steps cannot be reused.
                    connection.ping().await?;
                    Ok(!connection.is_in_transaction())
                })
            } else {
                // The captureless ready future does not allocate on clean returns.
                Box::pin(poll_fn(|_| Poll::Ready(Ok(true))))
            }
        })
        .after_connect(move |connection, _| {
            Box::pin(async move {
            if identify_writer { writer_identity::install(connection).await?; }
            // This callback also runs when the pool replaces an expired connection.
            // A one-off PRAGMA through DatabaseConnection would only affect one member.
            let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut *connection).await?;
            let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut *connection).await?;
            let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut *connection).await?;
            if !journal.eq_ignore_ascii_case("delete") || synchronous != 3 || foreign_keys != 1 {
                return Err(SqlxError::Protocol(format!(
                    "SQLite connection mismatch: journal_mode={journal}, synchronous={synchronous}, foreign_keys={foreign_keys}; required DELETE/EXTRA/ON"
                )));
            }
            Ok(())
        })})
        .connect_with(options).await
        .map_err(|error| NGError::InitializationError(format!("SQLite durable connection failed: {error}")))?;
    Ok(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool))
}

#[cfg(test)]
mod tests {
    use super::{connect_database, init_db, open_read_pool, InstallationLock};
    use ng_gateway_domain::{
        error::NGError, lifecycle::installation::DatabaseOpen, settings::Sqlite,
    };
    use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
    use sea_orm::sqlx::{self, sqlite::SqliteConnection};
    use sqlx::{sqlite::SqliteResultLimitError, Error};
    use std::{
        error::Error as StdError, io::ErrorKind as StdErrorKind, sync::mpsc, thread::Builder,
        time::Duration,
    };
    use tempfile::TempDir;
    use tokio::{runtime::Handle, time};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn installation_remains_locked_after_pool_and_waiter_drop_until_native_join(
    ) -> Result<(), Box<dyn StdError>> {
        let directory = TempDir::new()?;
        let path = directory.path().join("installation.db");
        let config = Sqlite {
            path: path.to_path_buf(),
            max_read_connections: 1,
            ..Sqlite::default()
        };
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let rows = ByteBudget::try_new(config.result_storage_bytes)?;
        let native = NativeJoinScope::new(&Handle::current(), &original, 2)?;
        let (pool, lock) = init_db(
            &config,
            &native,
            &rows,
            DatabaseOpen::InitializeEmpty([0x41; 32].into()),
        )
        .await?;
        pool.close().await?;
        let (release, held) = mpsc::channel();
        let done = native
            .spawn(
                Builder::new(),
                || {},
                move || {
                    let _released = held.recv();
                },
            )
            .await?;
        drop((lock, native));
        assert!(
            matches!(InstallationLock::acquire(&path), Err(error) if error.kind() == StdErrorKind::WouldBlock)
        );
        release.send(())?;
        time::timeout(Duration::from_secs(5), done).await???;
        InstallationLock::acquire(&path)?.release()?;
        Ok(())
    }

    /// Read the native PRAGMAs on one checked-out physical connection.
    async fn verify_pragmas(
        connection: &mut SqliteConnection,
        expected_timeout: u64,
        phase: &str,
        member: u32,
    ) -> Result<(), Box<dyn StdError>> {
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut *connection)
            .await?;
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&mut *connection)
            .await?;
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut *connection)
            .await?;
        let timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut *connection)
            .await?;
        assert_eq!(
            (journal.as_str(), synchronous, foreign_keys),
            ("delete", 3, 1)
        );
        assert_eq!(timeout, i64::try_from(expected_timeout)?);
        println!(
            "NG_SQLITE_PRAGMAS phase={phase} member={member} journal={journal} synchronous={synchronous} foreign_keys={foreign_keys} busy_timeout_ms={timeout}"
        );
        Ok(())
    }

    /// Check every initial connection and one physical replacement at the real lifetime limit.
    #[tokio::test]
    async fn every_pool_connection_has_durable_settings() -> Result<(), Box<dyn StdError>> {
        let directory = TempDir::new()?;
        let path = directory.path().join("durability.db");
        let config = Sqlite {
            path: path
                .to_str()
                .ok_or("fixture database path must be UTF-8")?
                .into(),
            timeout: 1379,
            max_lifetime: 200,
            max_read_connections: 4,
            ..Sqlite::default()
        };
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let runtime_baseline = original.used_bytes();
        let native = NativeJoinScope::new(
            &Handle::current(),
            &original,
            usize::try_from(config.max_read_connections)?,
        )?;
        let registry_bytes = original.used_bytes();
        let row_data = ByteBudget::try_new(config.result_storage_bytes)?;
        let row_baseline = row_data.used_bytes();
        let (writer, _installation) = init_db(
            &config,
            &native,
            &row_data,
            DatabaseOpen::InitializeEmpty([0x41; 32].into()),
        )
        .await?;
        writer.close().await?;
        native.drain().await?;
        let database = open_read_pool(&config, &path, &native, &row_data).await?;
        let pool = database.get_sqlite_connection_pool();
        let mut held = Vec::new();
        for member in 1..=config.max_read_connections {
            let mut connection = pool.acquire().await?;
            verify_pragmas(&mut connection, config.timeout, "initial", member).await?;
            held.push(connection);
        }
        assert_eq!(pool.size(), config.max_read_connections);
        assert_eq!(pool.num_idle(), 0);
        let active_bytes = original.used_bytes();
        assert!(active_bytes > registry_bytes);

        // This marker is local to the retiring physical connection. All other members stay held.
        let mut retiring = held.pop().ok_or("physical connection to retire")?;
        sqlx::query("CREATE TEMP TABLE connection_marker (marker INTEGER)")
            .execute(&mut *retiring)
            .await?;
        let marker_query =
            "SELECT COUNT(*) FROM sqlite_temp_schema WHERE name = 'connection_marker'";
        let present: i64 = sqlx::query_scalar(marker_query)
            .fetch_one(&mut *retiring)
            .await?;
        assert_eq!(present, 1);
        time::sleep(Duration::from_millis(config.max_lifetime + 1)).await;
        drop(retiring);
        let mut replacement = pool.acquire().await?;
        let remaining: i64 = sqlx::query_scalar(marker_query)
            .fetch_one(&mut *replacement)
            .await?;
        assert_eq!(remaining, 0);
        verify_pragmas(
            &mut replacement,
            config.timeout,
            "replacement",
            config.max_read_connections,
        )
        .await?;
        assert_eq!(pool.size(), config.max_read_connections);
        assert_eq!(pool.num_idle(), 0);
        let sqlite_version: String = sqlx::query_scalar("SELECT sqlite_version()")
            .fetch_one(&mut *replacement)
            .await?;

        drop((held, replacement));
        database.close().await?;
        native.shutdown().await?;
        drop(native);
        assert_eq!(original.used_bytes(), runtime_baseline);
        assert_eq!(row_data.used_bytes(), row_baseline);
        println!(
            "NG_SQLITE_POOL sqlite_version={sqlite_version} physical_connections={} max_lifetime_ms={} retired_marker={present} replacement_marker={remaining} registry_bytes={registry_bytes} active_bytes={active_bytes} runtime_before={runtime_baseline} runtime_after={} row_before={row_baseline} row_after={}",
            config.max_read_connections,
            config.max_lifetime,
            original.used_bytes(),
            row_data.used_bytes()
        );
        Ok(())
    }

    /// A timeout beyond SQLite's signed millisecond input must fail before file or worker startup.
    #[tokio::test]
    async fn out_of_range_busy_timeout_is_rejected_before_sqlite_io(
    ) -> Result<(), Box<dyn StdError>> {
        let directory = TempDir::new()?;
        let path = directory.path().join("invalid-timeout.db");
        let config = Sqlite {
            path: path
                .to_str()
                .ok_or("fixture database path must be UTF-8")?
                .into(),
            timeout: u64::try_from(i32::MAX)? + 1,
            max_read_connections: 1,
            ..Sqlite::default()
        };
        let largest = Sqlite {
            timeout: u64::try_from(i32::MAX)?,
            ..config.clone()
        };
        largest.validate()?;
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let runtime_baseline = original.used_bytes();
        let native = NativeJoinScope::new(&Handle::current(), &original, 1)?;
        let row_data = ByteBudget::try_new(config.result_storage_bytes)?;
        let error = match init_db(
            &config,
            &native,
            &row_data,
            DatabaseOpen::InitializeEmpty([0x41; 32].into()),
        )
        .await
        {
            Err(error) => error,
            Ok((database, _installation)) => {
                database.close().await?;
                native.shutdown().await?;
                return Err("out-of-range SQLite busy timeout was admitted".into());
            }
        };
        let rejected = matches!(&error, NGError::ConfigurationError(reason) if reason.contains("SQLite busy timeout"));
        let file_created = path.try_exists()?;
        let shutdown = native.shutdown().await;
        drop(native);
        println!(
            "NG_SQLITE_TIMEOUT_REJECTION timeout_ms={} configuration_error={rejected} file_created={file_created} native_shutdown_ok={} runtime_before={runtime_baseline} runtime_after={} error={error}",
            config.timeout,
            shutdown.is_ok(),
            original.used_bytes()
        );
        assert!(rejected, "unexpected SQLite startup error: {error}");
        assert!(!file_created);
        shutdown?;
        assert_eq!(original.used_bytes(), runtime_baseline);
        Ok(())
    }

    #[tokio::test]
    async fn committed_operation_survives_close_and_reopen() -> Result<(), Box<dyn StdError>> {
        let directory = TempDir::new()?;
        let url = format!(
            "sqlite:{}?mode=rwc",
            directory.path().join("operation.db").display()
        );
        let config = Sqlite::default();
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let native = NativeJoinScope::new(
            &Handle::current(),
            &original,
            usize::try_from(config.max_read_connections)?,
        )?;
        let row_data = ByteBudget::try_new(config.result_storage_bytes)?;
        let database = connect_database(
            url.parse()?,
            &config,
            config.max_read_connections,
            false,
            &native,
            &row_data,
        )
        .await?;
        let pool = database.get_sqlite_connection_pool();
        sqlx::query("CREATE TABLE operation_test (id INTEGER PRIMARY KEY, state TEXT NOT NULL)")
            .execute(pool)
            .await?;
        let mut transaction = pool.begin().await?;
        sqlx::query("INSERT INTO operation_test (id, state) VALUES (1, 'dispatching')")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        database.close().await?;
        let reopened = connect_database(
            url.parse()?,
            &config,
            config.max_read_connections,
            false,
            &native,
            &row_data,
        )
        .await?;
        let state: String = sqlx::query_scalar("SELECT state FROM operation_test WHERE id = 1")
            .fetch_one(reopened.get_sqlite_connection_pool())
            .await?;
        assert_eq!(state, "dispatching");
        reopened.close().await?;
        native.shutdown().await?;
        Ok(())
    }

    /// The actual Gateway factory applies native/query limits and one shared row domain.
    #[tokio::test]
    async fn gateway_pool_refuses_oversize_and_retains_native_rows_until_release(
    ) -> Result<(), Box<dyn StdError>> {
        let directory = TempDir::new()?;
        let url = format!(
            "sqlite:{}?mode=rwc",
            directory.path().join("row-limits.db").display()
        );
        let config = Sqlite {
            max_read_connections: 2,
            max_value_bytes: 4096,
            max_result_rows: 3,
            max_result_bytes: 4096,
            result_storage_bytes: 4096,
            ..Sqlite::default()
        };
        let runtime_storage = ByteBudget::try_new(16 * 1024 * 1024)?;
        let row_data = ByteBudget::try_new(config.result_storage_bytes)?;
        let data_root = row_data.used_bytes();
        let native = NativeJoinScope::new(&Handle::current(), &runtime_storage, 2)?;
        let database = connect_database(
            url.parse()?,
            &config,
            config.max_read_connections,
            false,
            &native,
            &row_data,
        )
        .await?;
        let pool = database.get_sqlite_connection_pool();
        let mut first = pool.acquire().await?;
        let mut second = pool.acquire().await?;
        let error = sqlx::query("SELECT zeroblob(4097)")
            .fetch_one(&mut *first)
            .await
            .expect_err("Gateway options must reach the actual native connection");
        assert!(matches!(error, Error::Database(ref source)
            if source.code().as_deref() == Some("18")));
        let error = sqlx::query("SELECT zeroblob(2500), zeroblob(2500)")
            .fetch_one(&mut *first)
            .await
            .expect_err("all native result columns must share the Gateway query cap");
        assert!(matches!(error, Error::Decode(ref source)
            if matches!(source.downcast_ref::<SqliteResultLimitError>(),
                Some(SqliteResultLimitError::Bytes { limit: 4096 }))));
        let held = sqlx::query("SELECT zeroblob(3000)")
            .fetch_one(&mut *first)
            .await?;
        let error = sqlx::query("SELECT zeroblob(3000)")
            .fetch_one(&mut *second)
            .await
            .expect_err("two pool connections must not receive fresh equivalent budgets");
        assert!(matches!(error, Error::Decode(ref source)
            if matches!(source.downcast_ref::<SqliteResultLimitError>(),
                Some(SqliteResultLimitError::RetainedData { limit: 4096 }))));
        drop(held);
        let held = sqlx::query("SELECT zeroblob(3000)")
            .fetch_one(&mut *second)
            .await?;
        drop((first, second));
        database.close().await?;
        native.shutdown().await?;
        assert!(row_data.used_bytes() >= data_root + 3000);
        drop(held);
        assert_eq!(row_data.used_bytes(), data_root);
        Ok(())
    }
}
