#![forbid(unsafe_code)]
use crate::installation::{InstallationLease, InstallationLock};
pub mod installation;
mod sql;
pub mod writer_identity;

use ng_gateway_domain::{
    error::{
        init::InitContextError,
        lifecycle::{ShutdownComponent, ShutdownStageFailure, StartupFailure},
        storage::StorageError,
        NGError, NGResult,
    },
    lifecycle::installation::DatabaseOpen,
    settings::{Sqlite, SqliteWriterSettings},
};
use ng_gateway_models::lifecycle::StartupStage;
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget},
    execution::ProcessMemory,
};
use sea_orm::DatabaseConnection;
use sql::sqlite;
use std::{ops::AsyncFnOnce, sync::Arc};
use tokio::runtime::Handle;
use tracing::{info, instrument};

/// The physical SQLite pool and the native work required to retire it.
pub struct SqliteStorage {
    db_conn: DatabaseConnection,
    /// Transferred to the single writer after catalog initialization.
    write_connection: Option<DatabaseConnection>,
    write_limits: SqliteWriterSettings,
    /// Original process registry drained after every native SQLite client retires.
    native: NativeJoinScope,
    /// Original DB row-data domain retained across all pool connections and results.
    row_data: ByteBudget,
    installation: Option<Arc<InstallationLock>>,
    access: DatabaseOpen,
}

impl SqliteStorage {
    /// Open the physical pool under the original runtime and row budgets.
    pub async fn connect(
        config: &Sqlite,
        memory: ProcessMemory,
        access: DatabaseOpen,
    ) -> NGResult<Self, InitContextError> {
        let original_runtime = memory.runtime().clone();
        let runtime = Handle::try_current().map_err(|cause| InitContextError::Component {
            stage: "database runtime",
            cause: Box::new(cause),
        })?;
        let capacity = usize::try_from(config.max_read_connections).map_err(|cause| {
            InitContextError::Component {
                stage: "database native capacity",
                cause: Box::new(cause),
            }
        })?;
        let capacity = capacity
            .checked_add(usize::from(access != DatabaseOpen::Client))
            .ok_or_else(|| InitContextError::Component {
                stage: "database native capacity",
                cause: "SQLite connection count overflow".into(),
            })?;
        let native =
            NativeJoinScope::new(&runtime, &original_runtime, capacity).map_err(|cause| {
                InitContextError::Component {
                    stage: "database native registry",
                    cause: Box::new(cause),
                }
            })?;
        let row_data = memory
            .category(config.result_storage_bytes)
            .map_err(|cause| InitContextError::Component {
                stage: "database row data capacity",
                cause: Box::new(cause),
            })?;
        let (first, installation) = match sqlite::init_db(config, &native, &row_data, access).await
        {
            Ok(opened) => opened,
            Err(primary) => {
                let primary = InitContextError::Component {
                    stage: "SQLite pool",
                    cause: Box::new(primary),
                };
                return Err(Self::retire_startup(&native, primary).await);
            }
        };
        let (db_conn, write_connection) = if let Some(lock) = &installation {
            match sqlite::open_read_pool(config, &lock.path, &native, &row_data).await {
                Ok(reader) => (reader, Some(first)),
                Err(primary) => {
                    let cleanup = first
                        .close()
                        .await
                        .err()
                        .map(StorageError::database)
                        .map(NGError::from);
                    let cause = InitContextError::Component {
                        stage: "SQLite read pool",
                        cause: Box::new(NGError::ApplicationStartup(Arc::new(StartupFailure {
                            stage: StartupStage::Database,
                            primary,
                            retirement: None,
                            cleanup,
                        }))),
                    };
                    return Err(Self::retire_startup(&native, cause).await);
                }
            }
        } else {
            (first, None)
        };
        Ok(Self {
            db_conn,
            write_connection,
            write_limits: config.writer,
            native,
            row_data,
            installation,
            access,
        })
    }

    /// Return the catalog authority attached to this physical pool.
    pub fn access(&self) -> DatabaseOpen {
        self.access
    }

    /// Keep this run's original OS lock through the final post-database process report.
    pub fn retain_run_lease(&self) -> NGResult<InstallationLease> {
        match (&self.installation, self.access) {
            (Some(lock), DatabaseOpen::Run(_)) => Ok(lock.retain()?),
            _ => Err(NGError::ServiceUnavailable),
        }
    }

    /// Transfer the one writable pool to its process owner; independent clients have none.
    pub fn take_writer(&mut self) -> Option<DatabaseConnection> {
        self.write_connection.take()
    }

    /// The limits validated for the installation's writer.
    pub fn writer_limits(&self) -> SqliteWriterSettings {
        self.write_limits
    }

    /// Original storage domain retained through native SQLite retirement.
    pub fn runtime_budget(&self) -> &ByteBudget {
        self.native.budget()
    }

    /// Complete the catalog installation before its repository ports are published.
    pub async fn initialize(
        self,
        install: impl AsyncFnOnce(&DatabaseConnection) -> NGResult<()>,
    ) -> NGResult<Self, InitContextError> {
        if let Err(primary) = install(self.write_connection.as_ref().unwrap_or(&self.db_conn)).await
        {
            // Keep ownership until both the pool and the native registry have retired.
            let cleanup = self.close().await.err();
            let primary = InitContextError::Component {
                stage: "database boot",
                cause: Box::new(NGError::ApplicationStartup(Arc::new(StartupFailure {
                    stage: StartupStage::Database,
                    primary,
                    retirement: None,
                    cleanup,
                }))),
            };
            return Err(primary);
        }
        info!("SQLite storage initialized successfully");
        Ok(self)
    }

    async fn retire_startup(
        native: &NativeJoinScope,
        primary: InitContextError,
    ) -> InitContextError {
        match native.shutdown().await {
            Ok(()) => primary,
            Err(error) => InitContextError::Component {
                stage: "database initialization and native retirement",
                cause: Box::new(NGError::ApplicationStartup(Arc::new(StartupFailure {
                    stage: StartupStage::Database,
                    primary: NGError::from(primary),
                    retirement: None,
                    cleanup: Some(NGError::from(error)),
                }))),
            },
        }
    }

    /// Borrow the exact pool for the repository owning its installation and transactions.
    pub fn connection(&self) -> &DatabaseConnection {
        &self.db_conn
    }

    /// Retire the pool and its native work, independently retaining any cleanup failure.
    #[instrument(name = "db_close", skip_all)]
    pub async fn close(&self) -> NGResult<()> {
        info!("🛑 Closing database connections...");
        let bootstrap_closed = match &self.write_connection {
            Some(bootstrap) => bootstrap.clone().close().await,
            None => Ok(()),
        };
        let closed = self
            .db_conn
            .clone()
            .close()
            .await
            .and(bootstrap_closed)
            .map_err(StorageError::database)
            .map_err(NGError::from);
        let joined = self.native.shutdown().await.map_err(NGError::from);
        match (closed, joined) {
            (Err(primary), Err(retirement)) => {
                return Err(NGError::StdError(Box::new(
                    ShutdownStageFailure::Retirement {
                        primary: Arc::new(ShutdownStageFailure::Failed {
                            component: ShutdownComponent::Database,
                            cause: primary,
                        }),
                        retirement,
                    },
                )));
            }
            (closed, joined) => closed.and(joined)?,
        }
        if let Some(installation) = &self.installation {
            installation.release()?;
        }
        info!(
            retained_row_data_and_capacity_bytes = self.row_data.used_bytes(),
            row_data_capacity_limit = self.row_data.limit(),
            "Database connections closed; retained row data remains with its consumers"
        );
        Ok(())
    }
}
