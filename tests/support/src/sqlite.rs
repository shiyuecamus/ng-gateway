//! Create and observe real SQLite installations owned by tests.

use ng_gateway_domain::{
    domain::{
        control::{
            intent::OriginalIntent,
            target::{
                Format, RegisteredTarget, Resolution, ResolvedControlTarget, UserAuthorization,
            },
            ControlRegistration,
        },
        driver::DriverArtifactIdentity,
    },
    enums::common::{OsArch, OsType},
    error::{
        storage::{StorageError, WriterError},
        NGResult,
    },
    lifecycle::{host_build::HostBuildFingerprint, installation::DatabaseOpen, StartupContext},
    settings::{RuntimeSettings, Sqlite},
};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    value::NGValue,
};
use ng_gateway_repository::{control_operation::ControlError, installation::SqliteRepository};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
    cancellation::{Cancellation, CancellationError},
};
use ng_gateway_sdk::{ingress::IngressGeneration, sdk};
use ng_gateway_storage::SqliteStorage;
use sea_orm::{
    sqlx::{self, sqlite::SqliteResultLimitError},
    DatabaseConnection, DbErr, RuntimeErr, SqlxSqliteConnector,
};
use serde_json::Value;
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    Error as SqlxError,
};
use std::{
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use uuid::Uuid;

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

/// Encode an inert fixture's already ordered input using the first-party canonical JSON map.
pub fn intent(value: &Value) -> OriginalIntent {
    serde_json::to_string(value)
        .expect("fixture JSON")
        .try_into()
        .expect("valid fixture document")
}

/// Fully resolved control fixture for storage, history and API tests.
pub fn resolution(channel: i32, device: i32, label: &str) -> Arc<Resolution> {
    Arc::new(Resolution {
        channel_id: channel.try_into().expect("fixture channel"),
        device_id: device.try_into().expect("fixture device"),
        channel_name: "test channel".into(),
        device_name: label.into(),
        association: IngressGeneration {
            config_epoch: ConfigEpoch::initial(),
            session_epoch: SessionEpoch::initial(),
        },
        driver_artifact: DriverArtifactIdentity {
            checksum: "ab".repeat(32),
            driver_type: "test".into(),
            version: "1.0".into(),
            sdk_version: "1.0".into(),
            boot_contract: sdk::SDK_BOOT_CONTRACT.into(),
            os_type: OsType::Linux,
            os_arch: OsArch::Arm64,
            size: 1,
        },
        protocol_binding: None,
        target: ResolvedControlTarget::Point {
            point_id: 7.try_into().expect("fixture point"),
            point_key: "open".into(),
            point_name: "open".into(),
            logical: NGValue::Boolean(true).try_into().expect("fixture logical"),
            wire: NGValue::Boolean(true).try_into().expect("fixture wire"),
        },
    })
}

/// Registered target including a separate historical credential witness for human controls.
pub fn registered_target(principal: &str, label: &str) -> RegisteredTarget {
    RegisteredTarget {
        format: Format::Resolved,
        resolution: resolution(1, 2, label),
        user_authorization: principal
            .strip_prefix("user:")
            .and_then(|id| id.parse().ok())
            .map(|user_id| UserAuthorization {
                user_id,
                session_id: Uuid::from_u128(7),
                credential_generation: 1_i64.try_into().expect("fixture generation"),
            }),
    }
}

/// Retain an owned test registration across the same queue handoff used by the host.
pub fn control_registration(
    value: &ControlRegistration,
    receiving: &Shared<DataLease>,
) -> Result<Shared<ControlRegistration>, ControlError> {
    Shared::try_new(receiving.budget(), || value.clone())
        .map_err(|_| ControlError::ReceivingCapacity)
}

/// Connection-local observations on the private installation under test.
/// Setup queries use a separate fixture connection.
pub struct ObservedPools {
    /// The physical reader used by the installed ports.
    pub reader: DatabaseConnection,
    /// The serialized application writer. Only attach observer hooks here.
    pub writer: DatabaseConnection,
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

    /// Retain the physical pools before handing the fresh installation to the repository.
    pub async fn observe_fresh_pools(
        config: &Sqlite,
        original: ByteBudget,
    ) -> Result<(SqliteRepository, ObservedPools), Box<dyn StdError>> {
        let mut writer = None;
        let storage = SqliteStorage::connect(
            config,
            original.into(),
            DatabaseOpen::InitializeEmpty([0x41; 32].into()),
        )
        .await?
        .initialize(async |connection| {
            writer = Some(connection.clone());
            Ok(())
        })
        .await?;
        let pools = ObservedPools {
            reader: storage.connection().clone(),
            writer: writer.ok_or("no writer for new installation")?,
        };
        Ok((SqliteRepository::install(storage).await?, pools))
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
