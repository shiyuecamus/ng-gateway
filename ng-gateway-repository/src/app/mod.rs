mod configuration;
mod queue_quota;
mod read;

use crate::{
    app_ext::clear_app,
    persistence::{
        app::{
            ActiveModel as AppActiveModel, Column as AppColumn, Entity as App, Model as AppModel,
        },
        app_sub::{Column as AppSubColumn, Entity as AppSub},
        configuration_state::ConfigurationState,
    },
    resource_alarm::SqliteQuotaAlarms,
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    domain::app_sub::AppSubInfo,
    error::{
        storage::{StorageError, TransactionRollbackFailure},
        NGError, NGResult, StorageResult,
    },
    ports::{
        app::{AppDeletionStore, AppReferenceReader},
        app_read::{AppRead, AppReadError, AppReader, AppRows},
    },
    web::input::RequestInput,
};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, PaginatorTrait, QueryFilter, TransactionTrait,
};

/// Repository for northward app operations.
pub(crate) struct AppRepository {
    db: DatabaseConnection,
}

impl AppRepository {
    /// Attach the installed pool to application transactions.
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Create new northward app
    async fn create<C>(db: &C, mut app: AppActiveModel) -> StorageResult<AppModel>
    where
        C: ConnectionTrait,
    {
        app.desired_revision = Set(1);
        app.applied_revision = Set(None);
        app.configuration_state = Set(ConfigurationState::Pending);
        app.activation_error = Set(None);
        app.configuration_updated_at = Set(Some(Utc::now()));
        app.insert(db).await.map_err(StorageError::database)
    }

    /// Read startup topology with the subscription reduced to its domain projection.
    async fn find_with_sub<C>(db: &C) -> StorageResult<Vec<(AppModel, Option<AppSubInfo>)>>
    where
        C: ConnectionTrait,
    {
        Ok(App::find()
            .find_also_related(AppSub)
            .all(db)
            .await
            .map_err(StorageError::database)?
            .into_iter()
            .map(|(app, subscription)| (app, subscription.map(AppSubInfo::from)))
            .collect())
    }
}

#[async_trait]
impl AppReferenceReader for AppRepository {
    async fn references_plugin(&self, plugin_id: i32) -> StorageResult<bool> {
        Ok(App::find()
            .filter(AppColumn::PluginId.eq(plugin_id))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?
            > 0)
    }
}

#[async_trait(?Send)]
impl AppReader for AppRepository {
    async fn read(
        &self,
        selection: AppRead,
        receiving: &RequestInput<()>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn AppRows),
    ) -> Result<bool, AppReadError> {
        let receiving = receiving.storage_credit();
        let snapshot = match selection {
            AppRead::Page(query) => {
                Some(read::AppSnapshot::select_page(&self.db, query, receiving).await?)
            }
            AppRead::List => Some(read::AppSnapshot::select_list(&self.db, receiving).await?),
            AppRead::Detail(id) => {
                read::AppSnapshot::select_detail(&self.db, id, receiving).await?
            }
        };
        let Some(snapshot) = snapshot else {
            return Ok(false);
        };
        consume(&snapshot);
        Ok(true)
    }
}

#[async_trait]
impl AppDeletionStore for AppRepository {
    async fn delete(&self, app_id: i32) -> NGResult<()> {
        let transaction = self.db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<()> = async {
            clear_app(&transaction, app_id)
                .await
                .map_err(StorageError::database)?;

            AppSub::delete_many()
                .filter(AppSubColumn::AppId.eq(app_id))
                .exec(&transaction)
                .await
                .map_err(StorageError::database)?;

            SqliteQuotaAlarms::archive_app(&transaction, app_id).await?;
            App::delete_by_id(app_id)
                .exec(&transaction)
                .await
                .map_err(StorageError::database)?;

            Ok(())
        }
        .await;
        match result {
            Ok(()) => transaction
                .commit()
                .await
                .map_err(StorageError::database)
                .map_err(NGError::from),
            Err(primary) => match transaction.rollback().await {
                Ok(()) => Err(primary),
                Err(rollback) => {
                    let failure = TransactionRollbackFailure {
                        primary,
                        rollback: StorageError::database(rollback),
                    };
                    Err(StorageError::TransactionRollback(Box::new(failure)).into())
                }
            },
        }
    }
}
