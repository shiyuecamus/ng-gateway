pub mod read;

use crate::{get_db_connection, resource_alarm::QuotaAlarmStore};
use chrono::Utc;
use ng_gateway_error::{storage::StorageError, NGError, NGResult, StorageResult};
use ng_gateway_models::{
    domain::{
        app::AppPageParams,
        configuration::ConfigurationState,
        resource_quota::{northward_app_queue::StoredAppQueueQuota, QuotaAmount},
    },
    entities::{
        app::{
            ActiveModel as AppActiveModel, Column as AppColumn, Entity as App, Model as AppModel,
        },
        app_ext::{Column as AppExtColumn, Entity as AppExt},
        app_sub::{Column as AppSubColumn, Entity as AppSub, Model as AppSubModel},
    },
    enums::common::Status,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::northward::model::QueuePolicy;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionError, TransactionTrait,
};
use serde::Deserialize;

#[derive(FromQueryResult)]
struct AppQueueRow {
    id: i32,
    queue_policy: serde_json::Value,
    status: Status,
    desired_revision: i64,
    applied_revision: Option<i64>,
    configuration_state: ConfigurationState,
}

impl TryFrom<AppQueueRow> for StoredAppQueueQuota {
    type Error = NGError;

    fn try_from(row: AppQueueRow) -> NGResult<Self> {
        let revision = |value| {
            u64::try_from(value)
                .ok()
                .filter(|revision| *revision > 0)
                .map(QuotaAmount)
                .ok_or_else(|| NGError::InvalidStateError("Invalid stored app revision".into()))
        };
        let desired_revision = revision(row.desired_revision)?;
        let applied_revision = row.applied_revision.map(revision).transpose()?;
        if applied_revision.is_some_and(|applied| applied.0 > desired_revision.0)
            || (matches!(
                row.configuration_state,
                ConfigurationState::Active | ConfigurationState::Disabled
            ) && applied_revision != Some(desired_revision))
        {
            return Err(NGError::InvalidStateError(
                "Incoherent stored app queue revisions".into(),
            ));
        }
        let policy = QueuePolicy::deserialize(&row.queue_policy)
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        policy
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        Ok(Self {
            app_id: row.id,
            desired_revision,
            applied_revision,
            enabled: row.status == Status::Enabled,
            state: row.configuration_state,
            policy,
        })
    }
}

/// Repository for northward app operations
pub struct AppRepository;

impl AppRepository {
    /// Create new northward app
    pub async fn create<C>(db: &C, mut app: AppActiveModel) -> StorageResult<AppModel>
    where
        C: ConnectionTrait,
    {
        app.desired_revision = Set(1);
        app.applied_revision = Set(None);
        app.configuration_state = Set(ConfigurationState::Pending);
        app.activation_error = Set(None);
        app.configuration_updated_at = Set(Some(Utc::now()));
        Ok(app.insert(db).await?)
    }

    /// Delete northward app and all its subscriptions in a single transaction
    pub async fn delete_deep(db: &sea_orm::DatabaseConnection, id: i32) -> NGResult<()> {
        db.transaction::<_, _, NGError>(|txn| {
            Box::pin(async move {
                // Ensure plugin-specific extensions are cleaned up to avoid orphaned rows.
                //
                // Note: We do not rely on database-level FK cascades here because current
                // schema initializers do not declare explicit foreign key constraints.
                AppExt::delete_many()
                    .filter(AppExtColumn::AppId.eq(id))
                    .exec(txn)
                    .await?;

                AppSub::delete_many()
                    .filter(AppSubColumn::AppId.eq(id))
                    .exec(txn)
                    .await?;

                QuotaAlarmStore::archive_app(txn, id).await?;
                App::delete_by_id(id).exec(txn).await?;

                Ok(())
            })
        })
        .await
        .map_err(|e| match e {
            TransactionError::Connection(db_err) => NGError::from(db_err),
            TransactionError::Transaction(err) => err,
        })?;
        Ok(())
    }

    /// Receive complete joined app pages in the original input domain.
    pub async fn page(
        params: AppPageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<read::AppSnapshot, read::ReadError> {
        read::AppSnapshot::page(get_db_connection().await?, params, receiving).await
    }
    /// Receive the original unordered complete joined app list.
    pub async fn list(receiving: &Shared<DataLease>) -> Result<read::AppSnapshot, read::ReadError> {
        read::AppSnapshot::list(get_db_connection().await?, receiving).await
    }
    /// Capture one complete app projection, preserving absence separately from invalid data.
    pub async fn detail(
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<read::AppSnapshot>, read::ReadError> {
        read::AppSnapshot::detail(get_db_connection().await?, id, receiving).await
    }

    /// Read the original app queue policy and revision without selecting plugin configuration.
    pub async fn queue_quota(
        db: &impl ConnectionTrait,
        app_id: i32,
    ) -> NGResult<Option<StoredAppQueueQuota>> {
        App::find_by_id(app_id)
            .select_only()
            .columns([
                AppColumn::Id,
                AppColumn::QueuePolicy,
                AppColumn::Status,
                AppColumn::DesiredRevision,
                AppColumn::AppliedRevision,
                AppColumn::ConfigurationState,
            ])
            .into_model::<AppQueueRow>()
            .one(db)
            .await
            .map_err(StorageError::from)?
            .map(StoredAppQueueQuota::try_from)
            .transpose()
    }

    /// Find northward app by ID
    pub async fn find_by_id(id: i32) -> StorageResult<Option<AppModel>> {
        let db = get_db_connection().await?;
        Ok(App::find_by_id(id).one(&db).await?)
    }

    pub async fn find_with_sub<C>(db: &C) -> StorageResult<Vec<(AppModel, Option<AppSubModel>)>>
    where
        C: ConnectionTrait,
    {
        Ok(App::find().find_also_related(AppSub).all(db).await?)
    }

    /// Check if northward app exists by ID
    pub async fn exists_by_id(id: i32) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        Ok(App::find_by_id(id).count(&db).await? > 0)
    }

    /// Find northward apps by plugin ID
    pub async fn find_by_plugin_id(plugin_id: i32) -> StorageResult<Vec<AppModel>> {
        let db = get_db_connection().await?;
        Ok(App::find()
            .filter(AppColumn::PluginId.eq(plugin_id))
            .order_by_asc(AppColumn::Id)
            .all(&db)
            .await?)
    }

    pub async fn exists_by_plugin_id(plugin_id: i32) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        Ok(App::find()
            .filter(AppColumn::PluginId.eq(plugin_id))
            .count(&db)
            .await?
            > 0)
    }
}
