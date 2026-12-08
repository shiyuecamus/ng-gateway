//! Create and observe real SQLite installations owned by tests.

use ng_gateway_domain::{
    domain::control::ControlRegistration,
    error::{
        storage::{StorageError, WriterError},
        NGResult,
    },
    lifecycle::{host_build::HostBuildFingerprint, installation::DatabaseOpen, StartupContext},
    settings::{RuntimeSettings, Sqlite},
};
use ng_gateway_repository::{control_operation::ControlError, installation::SqliteRepository};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
    cancellation::{Cancellation, CancellationError},
};
use ng_gateway_storage::SqliteStorage;
use sea_orm::{
    sqlx::{self, sqlite::SqliteResultLimitError},
    DatabaseConnection, DbErr, RuntimeErr, SqlxSqliteConnector,
};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    Error as SqlxError,
};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::TempDir;

/// Give an isolated configuration recovery test a real, cancellable startup window.
pub fn startup_context(original: &ByteBudget) -> Result<StartupContext, CancellationError> {
    Ok(StartupContext {
        deadline: Instant::now() + Duration::from_secs(10),
        cancellation: Cancellation::scope(None, original.clone())?,
    })
}

/// Recover the concrete SQLite failure from the installed port's error.
pub fn database_cause(error: &StorageError) -> Option<&DbErr> {
    match error {
        StorageError::DBError(cause) => cause.downcast_ref(),
        StorageError::Writer(WriterError::RolledBack { cause, .. }) => cause.downcast_ref(),
        _ => None,
    }
}

/// Observe the result limit through the native query and decoder error layers.
pub fn sqlite_row_limit(error: &StorageError) -> Option<&SqliteResultLimitError> {
    let DbErr::Query(RuntimeErr::SqlxError(driver)) = database_cause(error)? else {
        return None;
    };
    let SqlxError::Decode(cause) = driver.as_ref() else {
        return None;
    };
    cause.downcast_ref()
}

/// Retain an owned test registration across the same queue handoff used by the host.
pub fn control_registration(
    value: &ControlRegistration,
    receiving: &Shared<DataLease>,
) -> Result<Shared<ControlRegistration>, ControlError> {
    Shared::try_new(receiving.budget(), || value.clone())
        .map_err(|_| ControlError::ReceivingCapacity)
}

/// Own the directory for an installed SQLite fixture throughout the caller's test.
pub struct InstalledSqlite {
    path: PathBuf,
    _directory: TempDir,
}

impl InstalledSqlite {
    /// Run the product initializer on a fresh file and retire its installation pool.
    pub async fn new() -> NGResult<Self> {
        let directory = TempDir::new()?;
        let path = directory.path().join("gateway.db");
        Self::initialize_at(&path).await?;
        Ok(Self {
            path,
            _directory: directory,
        })
    }

    /// Install or validate a test-owned file through the normal repository startup.
    pub async fn initialize_at(path: &Path) -> NGResult<()> {
        Self::open_at(path).await?.close().await
    }

    /// Reopen the same installed file using the product repository owner.
    pub async fn open_repository(&self) -> NGResult<SqliteRepository> {
        Self::open_at(&self.path).await
    }

    /// Open the install owner over a path retained by an independent fixture.
    pub async fn open_at(path: &Path) -> NGResult<SqliteRepository> {
        let config = Self::config(path)?;
        let budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
        let mode = if path.try_exists()? {
            DatabaseOpen::Run([0x41; 32].into())
        } else {
            DatabaseOpen::InitializeEmpty([0x41; 32].into())
        };
        Ok(SqliteRepository::open(&config, budget.into(), mode).await?)
    }

    /// Observe the same physical pool as the installed ports for a test-owned file.
    pub async fn open_at_with_pool(
        path: &Path,
    ) -> NGResult<(SqliteRepository, DatabaseConnection)> {
        let config = Self::config(path)?;
        let budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
        Self::open_with_pool(&config, budget, [0x41; 32].into()).await
    }

    /// Keep the service's actual read connection for connection-local TEMP projections.
    pub async fn open_at_with_reader_pool(
        path: &Path,
    ) -> NGResult<(SqliteRepository, DatabaseConnection)> {
        let config = Self::config(path)?;
        let original = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
        Self::open_with_reader_pool(&config, original, [0x41; 32].into()).await
    }

    /// Open a separate fixture mutation connection while the real repository holds its run lock.
    pub async fn open_with_pool(
        config: &Sqlite,
        original: ByteBudget,
        build: HostBuildFingerprint,
    ) -> NGResult<(SqliteRepository, DatabaseConnection)> {
        let (installed, _) = Self::open_with_reader_pool(config, original, build).await?;
        Ok((installed, Self::fixture_connection(config).await?))
    }

    /// Expose the exact reader to fixtures which install connection-local TEMP projections.
    pub async fn open_with_reader_pool(
        config: &Sqlite,
        original: ByteBudget,
        build: HostBuildFingerprint,
    ) -> NGResult<(SqliteRepository, DatabaseConnection)> {
        let mode = if config.database_file().try_exists()? {
            DatabaseOpen::Run(build)
        } else {
            DatabaseOpen::InitializeEmpty(build)
        };
        let storage = SqliteStorage::connect(config, original.into(), mode).await?;
        let observation = storage.connection().clone();
        Ok((SqliteRepository::install(storage).await?, observation))
    }

    /// Test-only SQL setup never borrows the service's private writer connection.
    pub async fn fixture_connection(config: &Sqlite) -> NGResult<DatabaseConnection> {
        let options = SqliteConnectOptions::new()
            .filename(config.database_file())
            .foreign_keys(true)
            .busy_timeout(Duration::from_millis(config.timeout));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(StorageError::database)?;
        Ok(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool))
    }

    /// One physical service reader at a test-owned installation path.
    pub fn config(path: &Path) -> StdResult<Sqlite> {
        let path = path
            .to_str()
            .ok_or_else(|| IoError::from(StdErrorKind::InvalidInput))?;
        Ok(Sqlite {
            path: path.into(),
            max_read_connections: 1,
            ..Sqlite::default()
        })
    }

    /// Borrow the actual installed database path for the test's separate physical pool.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Address the same file from SeaORM connection options.
    pub fn url(&self) -> String {
        format!("sqlite:{}", self.path.display())
    }
}
