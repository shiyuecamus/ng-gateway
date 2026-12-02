mod read;

use crate::persistence::{
    app::{Column as AppColumn, Entity as App},
    app_sub::{ActiveModel, Column, Entity, Ids},
    begin_writer,
    channel::Entity as Channel,
    device::Entity as Device,
    integer_enum::Status,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::app_sub::{
        AppSubInfo, AppSubSelection, AppSubUpdate, ChannelDeviceTree, DeviceTreeNode, NewAppSub,
    },
    error::{storage::StorageError, NGError, NGResult, StorageResult},
    ports::app_sub::{
        AppSubPreparation, AppSubRead, AppSubReadError, AppSubReader, AppSubRows, AppSubStore,
    },
};
use ng_gateway_models::change::{NullablePatch, Patch};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, DatabaseTransaction,
    EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};

/// Repository for durable subscription changes and reads.
pub(crate) struct AppSubRepository {
    db: DatabaseConnection,
}

impl AppSubRepository {
    /// Attach the installed storage pool to the subscription capability.
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Read only the desired state needed to decide whether the committed change has a live route.
    async fn app_disabled(db: &DatabaseTransaction, app_id: i32) -> NGResult<bool> {
        Ok(App::find_by_id(app_id)
            .select_only()
            .column(AppColumn::Status)
            .into_tuple::<Status>()
            .one(db)
            .await
            .map_err(StorageError::database)?
            == Some(Status::Disabled))
    }
}

#[async_trait(?Send)]
impl AppSubReader for AppSubRepository {
    async fn read(
        &self,
        selection: AppSubRead,
        receiving: &Shared<DataLease>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn AppSubRows),
    ) -> Result<(), AppSubReadError> {
        let snapshot = match selection {
            AppSubRead::List => read::AppSubSnapshot::list(&self.db, receiving).await?,
            AppSubRead::Page(query) => {
                read::AppSubSnapshot::page(&self.db, query, receiving).await?
            }
        };
        consume(&snapshot);
        Ok(())
    }

    async fn device_tree(&self) -> StorageResult<Vec<ChannelDeviceTree>> {
        let tree = Channel::find()
            .find_with_related(Device)
            .all(&self.db)
            .await
            .map_err(StorageError::database)?
            .into_iter()
            .map(|(channel, devices)| ChannelDeviceTree {
                id: channel.id,
                name: channel.name,
                devices: devices
                    .into_iter()
                    .map(|device| DeviceTreeNode {
                        id: device.id,
                        name: device.device_name,
                    })
                    .collect(),
            })
            .collect();
        Ok(tree)
    }
}

#[async_trait]
impl AppSubStore for AppSubRepository {
    async fn create(&self, sub: NewAppSub, prepare: &mut AppSubPreparation<'_>) -> NGResult<()> {
        let transaction = begin_writer(&self.db).await?;
        prepare(AppSubSelection {
            app_id: sub.app_id,
            app_disabled: Self::app_disabled(&transaction, sub.app_id).await?,
            all_devices: sub.all_devices,
            device_ids: sub.device_ids.as_deref(),
            priority: sub.priority,
        })?;
        ActiveModel {
            app_id: Set(sub.app_id),
            all_devices: Set(sub.all_devices),
            device_ids: Set(sub.device_ids.map(Ids)),
            priority: Set(sub.priority),
            ..Default::default()
        }
        .insert(&transaction)
        .await
        .map_err(StorageError::database)?;
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(())
    }

    async fn update(
        &self,
        input: AppSubUpdate,
        prepare: &mut AppSubPreparation<'_>,
    ) -> NGResult<()> {
        let has_changes = input.has_changes();
        let transaction = if has_changes {
            begin_writer(&self.db).await?
        } else {
            self.db.begin().await.map_err(StorageError::database)?
        };
        let previous = Entity::find_by_id(input.id)
            .one(&transaction)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| NGError::Error("Northward subscription not found".into()))?;
        if !has_changes {
            transaction.commit().await.map_err(StorageError::database)?;
            return Ok(());
        }
        let selection = input.resolve(AppSubSelection {
            app_id: previous.app_id,
            app_disabled: Self::app_disabled(&transaction, previous.app_id).await?,
            all_devices: previous.all_devices,
            device_ids: previous.device_ids.as_ref().map(|ids| ids.0.as_slice()),
            priority: previous.priority,
        });
        prepare(selection)?;
        let mut replacement = previous.into_active_model();
        if let Patch::Set(value) = input.all_devices {
            replacement.all_devices = Set(value);
        }
        match input.device_ids {
            NullablePatch::Keep => {}
            NullablePatch::Set(values) => replacement.device_ids = Set(Some(Ids(values))),
            NullablePatch::Clear => replacement.device_ids = Set(None),
        }
        if let Patch::Set(value) = input.priority {
            replacement.priority = Set(value);
        }
        replacement
            .update(&transaction)
            .await
            .map_err(StorageError::database)?;
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(())
    }

    async fn delete(&self, id: i32, check: &(dyn Fn() -> NGResult<()> + Sync)) -> NGResult<i32> {
        let transaction = begin_writer(&self.db).await?;
        let existing = Entity::find_by_id(id)
            .one(&transaction)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| NGError::Error("Northward subscription not found".into()))?;
        check()?;
        Entity::delete_by_id(id)
            .exec(&transaction)
            .await
            .map_err(StorageError::database)?;
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(existing.app_id)
    }

    async fn find_by_app_id(&self, app_id: i32) -> StorageResult<Option<AppSubInfo>> {
        Ok(Entity::find()
            .filter(Column::AppId.eq(app_id))
            .order_by_asc(Column::Id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?
            .map(AppSubInfo::from))
    }
}
