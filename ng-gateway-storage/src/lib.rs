mod cache;
mod sql;

use crate::cache::moka::MokaCache;
use async_trait::async_trait;
use ng_gateway_domain::{
    cache::NGBaseCache,
    error::{
        init::InitContextError,
        lifecycle::{ShutdownComponent, ShutdownStageFailure, StartupFailure, StartupStage},
        storage::{CacheError, StorageError},
        NGError, NGResult,
    },
    settings::{CacheType, Settings, Sqlite},
    CacheProvider,
};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use sea_orm::DatabaseConnection;
use sql::sqlite;
use std::{any::Any, collections::HashMap, ops::AsyncFnOnce, sync::Arc, time::Duration};
use tokio::runtime::Handle;
use tracing::{info, instrument};

/// The physical SQLite pool and the native work required to retire it.
pub struct SqliteStorage {
    db_conn: DatabaseConnection,
    /// Original process registry drained after every native SQLite client retires.
    native: NativeJoinScope,
    /// Original DB row-data domain retained across all pool connections and results.
    row_data: ByteBudget,
}

impl SqliteStorage {
    /// Open the physical pool under the original runtime and row budgets.
    pub async fn connect(
        config: &Sqlite,
        original_runtime: ByteBudget,
    ) -> NGResult<Self, InitContextError> {
        let runtime = Handle::try_current().map_err(|cause| InitContextError::Component {
            stage: "database runtime",
            cause: Box::new(cause),
        })?;
        let capacity = usize::try_from(config.max_connections).map_err(|cause| {
            InitContextError::Component {
                stage: "database native capacity",
                cause: Box::new(cause),
            }
        })?;
        let native =
            NativeJoinScope::new(&runtime, &original_runtime, capacity).map_err(|cause| {
                InitContextError::Component {
                    stage: "database native registry",
                    cause: Box::new(cause),
                }
            })?;
        let row_data = ByteBudget::try_new(config.result_storage_bytes).map_err(|cause| {
            InitContextError::Component {
                stage: "database row data capacity",
                cause: Box::new(cause),
            }
        })?;
        let db_conn = match sqlite::init_db(config, &native, &row_data).await {
            Ok(db) => db,
            Err(primary) => {
                let primary = InitContextError::Component {
                    stage: "SQLite pool",
                    cause: Box::new(primary),
                };
                return Err(Self::retire_startup(&native, primary).await);
            }
        };
        Ok(Self {
            db_conn,
            native,
            row_data,
        })
    }

    /// Complete the catalog installation before its repository ports are published.
    pub async fn initialize(
        self,
        install: impl AsyncFnOnce(&DatabaseConnection) -> NGResult<()>,
    ) -> NGResult<Self, InitContextError> {
        if let Err(primary) = install(&self.db_conn).await {
            // Keep ownership until both the pool and the native registry have retired.
            let cleanup = self
                .db_conn
                .close()
                .await
                .err()
                .map(StorageError::database)
                .map(NGError::from);
            let primary = InitContextError::Component {
                stage: "database boot",
                cause: Box::new(NGError::ApplicationStartup(Arc::new(StartupFailure {
                    stage: StartupStage::Database,
                    primary,
                    retirement: None,
                    cleanup,
                }))),
            };
            return Err(Self::retire_startup(&self.native, primary).await);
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
        let closed = self
            .db_conn
            .clone()
            .close()
            .await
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
        info!(
            retained_row_data_and_capacity_bytes = self.row_data.used_bytes(),
            row_data_capacity_limit = self.row_data.limit(),
            "Database connections closed; retained row data remains with its consumers"
        );
        Ok(())
    }
}

#[derive(Debug)]
pub struct NGCacheProvider {
    prefix: String,
    delimiter: String,
    cache_type: CacheType,
    caches: HashMap<String, Arc<dyn Any + Send + Sync>>,
}

impl NGCacheProvider {
    /// Create new cache provider with pre-initialized caches
    pub fn new(prefix: &str, delimiter: &str, cache_type: CacheType) -> Self {
        Self {
            prefix: prefix.into(),
            delimiter: delimiter.into(),
            cache_type,
            caches: HashMap::new(),
        }
    }
}

#[async_trait]
impl CacheProvider for NGCacheProvider {
    #[instrument(name = "init-cache-provider", skip(settings))]
    async fn init(settings: &Settings) -> NGResult<Arc<Self>, InitContextError> {
        let provider = Self::new(
            &settings.cache.prefix,
            &settings.cache.delimiter,
            settings.cache.r#type,
        );
        Ok(Arc::new(provider))
    }

    #[instrument(name = "create-cache", skip(self))]
    fn create_cache<V: Clone + Send + Sync + 'static>(
        &mut self,
        cache_name: &str,
        max_capacity: Option<u64>,
        ttl: Option<Duration>,
    ) -> NGResult<(), CacheError> {
        if self.caches.contains_key(cache_name) {
            return Err(CacheError::AlreadyExists(format!(
                "Cache already exists: {}",
                cache_name
            )));
        }

        let full_prefix = format!("{}{}{}", self.prefix, self.delimiter, cache_name);
        let cache = match self.cache_type {
            CacheType::Moka => {
                MokaCache::<V>::new(cache_name.to_string(), full_prefix, max_capacity, ttl)
            }
        };
        let cache: Arc<dyn NGBaseCache<Value = V> + Send + Sync> = Arc::new(cache);
        self.caches.insert(cache_name.to_string(), Arc::new(cache));
        info!("Cache created successfully: {}", cache_name);
        Ok(())
    }

    fn get_cache<V>(
        &self,
        cache_name: &str,
    ) -> NGResult<Arc<dyn NGBaseCache<Value = V> + Send + Sync>, CacheError>
    where
        V: Clone + Send + Sync + 'static,
    {
        self.caches
            .get(cache_name)
            .and_then(|cache| {
                cache
                    .downcast_ref::<Arc<dyn NGBaseCache<Value = V> + Send + Sync>>()
                    .map(Arc::clone)
            })
            .ok_or(CacheError::NotFound(cache_name.to_string()))
    }
}
