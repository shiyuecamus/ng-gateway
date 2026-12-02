//! Create and observe real SQLite installations owned by tests.

use ng_gateway_domain::{
    error::{storage::StorageError, NGResult},
    lifecycle::host_build::HostBuildFingerprint,
    settings::{RuntimeSettings, Sqlite},
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_storage::SqliteStorage;
use sea_orm::{
    sqlx::{self, sqlite::SqliteResultLimitError},
    DatabaseConnection, DbErr, RuntimeErr,
};
use std::{
    io,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

/// Recover the concrete SQLite failure from the installed port's error.
pub fn database_cause(error: &StorageError) -> Option<&DbErr> {
    match error {
        StorageError::DBError(cause) => cause.downcast_ref(),
        _ => None,
    }
}

/// Observe the result limit through the native query and decoder error layers.
pub fn sqlite_row_limit(error: &StorageError) -> Option<&SqliteResultLimitError> {
    let DbErr::Query(RuntimeErr::SqlxError(driver)) = database_cause(error)? else {
        return None;
    };
    let sqlx::Error::Decode(cause) = driver.as_ref() else {
        return None;
    };
    cause.downcast_ref()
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
        Ok(SqliteRepository::open(&config, budget, [0x41; 32].into()).await?)
    }

    /// Observe the same physical pool as the installed ports for a test-owned file.
    pub async fn open_at_with_pool(
        path: &Path,
    ) -> NGResult<(SqliteRepository, DatabaseConnection)> {
        let config = Self::config(path)?;
        let budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
        Self::open_with_pool(&config, budget, [0x41; 32].into()).await
    }

    /// Retain an observation handle as the physical pool is transferred to the repository.
    pub async fn open_with_pool(
        config: &Sqlite,
        original: ByteBudget,
        build: HostBuildFingerprint,
    ) -> NGResult<(SqliteRepository, DatabaseConnection)> {
        let storage = SqliteStorage::connect(config, original).await?;
        let observation = storage.connection().clone();
        let installed = SqliteRepository::install(storage, build).await?;
        Ok((installed, observation))
    }

    fn config(path: &Path) -> io::Result<Sqlite> {
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(Sqlite {
            path: path.into(),
            max_connections: 1,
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
