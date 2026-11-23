pub mod boot;
mod cache;
mod sql;

use crate::cache::moka::MokaCache;
use async_trait::async_trait;
use ng_gateway_error::{
    init::InitContextError,
    lifecycle::{ShutdownComponent, ShutdownStageFailure, StartupFailure, StartupStage},
    storage::{CacheError, StorageError},
    NGError, NGResult,
};
use ng_gateway_models::{
    cache::NGBaseCache,
    settings::{CacheType, Settings},
    CacheProvider, DbManager,
};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use sea_orm::DatabaseConnection;
use sql::sqlite;
use std::{any::Any, collections::HashMap, sync::Arc, time::Duration};
use tokio::runtime::Handle;
use tracing::{info, instrument};

/// Global database manager struct
pub struct NGDbManager {
    db_conn: Option<DatabaseConnection>,
    /// Original process registry drained after every native SQLite client retires.
    native: NativeJoinScope,
    /// Original DB row-data domain retained across all pool connections and results.
    row_data: ByteBudget,
}

#[async_trait]
impl DbManager for NGDbManager {
    #[inline]
    #[instrument(name = "init-db-manager", skip_all)]
    async fn init(
        settings: &Settings,
        original_runtime: ByteBudget,
    ) -> NGResult<Arc<Self>, InitContextError> {
        let runtime = Handle::try_current().map_err(|cause| InitContextError::Component {
            stage: "database runtime",
            cause: Box::new(cause),
        })?;
        let capacity = usize::try_from(settings.db.sqlite.max_connections).map_err(|cause| {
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
        let row_data =
            ByteBudget::try_new(settings.db.sqlite.result_storage_bytes).map_err(|cause| {
                InitContextError::Component {
                    stage: "database row data capacity",
                    cause: Box::new(cause),
                }
            })?;
        let initialized = async {
            let db = sqlite::init_db(&settings.db.sqlite, &native, &row_data)
                .await
                .map_err(|cause| InitContextError::Component {
                    stage: "SQLite pool",
                    cause: Box::new(cause),
                })?;
            if let Err(primary) = boot::initialize(&db).await {
                // The initializer remains the real owner until pool retirement finishes.
                let cleanup = db.close().await.err().map(NGError::from);
                return Err(InitContextError::Component {
                    stage: "database boot",
                    cause: Box::new(NGError::ApplicationStartup(Arc::new(StartupFailure {
                        stage: StartupStage::Database,
                        primary: NGError::from(primary),
                        retirement: None,
                        cleanup,
                    }))),
                });
            }

            Ok(db)
        }
        .await;
        let db_conn = match initialized {
            Ok(db) => db,
            Err(primary) => {
                // Successful retirement preserves the original stage and typed cause.
                let cleanup = match native.shutdown().await {
                    Ok(()) => return Err(primary),
                    Err(error) => Some(NGError::from(error)),
                };
                return Err(InitContextError::Component {
                    stage: "database initialization and native retirement",
                    cause: Box::new(NGError::ApplicationStartup(Arc::new(StartupFailure {
                        stage: StartupStage::Database,
                        primary: NGError::from(primary),
                        retirement: None,
                        cleanup,
                    }))),
                });
            }
        };

        let db_manager = Arc::new(NGDbManager {
            db_conn: Some(db_conn),
            native,
            row_data,
        });

        info!("Database manager initialized successfully");
        Ok(db_manager)
    }

    #[inline]
    fn get_connection(&self) -> NGResult<DatabaseConnection, StorageError> {
        self.db_conn
            .as_ref()
            .ok_or(StorageError::StorageUnavailable)
            .cloned()
    }

    #[inline]
    #[instrument(name = "db_close", skip_all)]
    async fn close(&self) -> NGResult<()> {
        info!("🛑 Closing database connections...");
        let closed = match &self.db_conn {
            Some(db) => db.clone().close().await.map_err(NGError::from),
            None => Ok(()),
        };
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
    #[inline]
    #[instrument(name = "init-cache-provider", skip(settings))]
    async fn init(settings: &Settings) -> NGResult<Arc<Self>, InitContextError> {
        let provider = Self::new(
            &settings.cache.prefix,
            &settings.cache.delimiter,
            settings.cache.r#type,
        );
        Ok(Arc::new(provider))
    }

    #[inline]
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

    #[inline]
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
