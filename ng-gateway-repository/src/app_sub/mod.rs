mod read;
mod write;

use crate::{
    app_sub::{read::AppSubSnapshot, write::Change},
    persistence::{
        app::{Column as AppColumn, Entity as App},
        app_sub::{Column, Entity},
        integer_enum::Status,
    },
    writer::SqliteWriter,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::app_sub::{
        AppSubInfo, DeviceDirectoryQuery, SubscriptionApp, SubscriptionChange, SubscriptionPreimage,
    },
    error::{storage::StorageError, NGResult, StorageResult},
    ports::app_sub::{AppSubRead, AppSubReadError, AppSubReader, AppSubRows, AppSubStore},
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, TransactionTrait,
};
use std::{sync::Arc, time::Instant};

/// Repository for durable subscription changes and reads.
pub(crate) struct AppSubRepository {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

impl AppSubRepository {
    /// Attach the installed storage pool to the subscription capability.
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
    }

    async fn app_state(db: &impl ConnectionTrait, id: i32) -> NGResult<SubscriptionApp> {
        let (status, desired_revision) = App::find_by_id(id)
            .select_only()
            .columns([AppColumn::Status, AppColumn::DesiredRevision])
            .into_tuple::<(Status, i64)>()
            .one(db)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| StorageError::EntityNotFound(format!("northward app {id}")))?;
        Ok(SubscriptionApp {
            id,
            desired_revision,
            disabled: status == Status::Disabled,
        })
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
            AppSubRead::List => AppSubSnapshot::list(&self.db, receiving).await?,
            AppSubRead::Page(query) => AppSubSnapshot::page(&self.db, query, receiving).await?,
        };
        consume(&snapshot);
        Ok(())
    }

    async fn device_directory(
        &self,
        query: DeviceDirectoryQuery,
        receiving: &DataLease,
        visit: &mut dyn for<'row> FnMut(i32, &'row str) -> Result<(), AppSubReadError>,
    ) -> Result<Option<i32>, AppSubReadError> {
        read::device_directory(&self.db, query, receiving, visit).await
    }
}

#[async_trait]
impl AppSubStore for AppSubRepository {
    async fn owner(&self, app_id: i32) -> NGResult<SubscriptionApp> {
        Self::app_state(&self.db, app_id).await
    }

    async fn preimage(
        &self,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<SubscriptionPreimage> {
        let tx = self.db.begin().await.map_err(StorageError::database)?;
        let (row, mut credit) = write::selection(&tx, id, receiving).await?;
        receiving.merge(&mut credit)?;
        let app = Self::app_state(&tx, row.app_id).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(SubscriptionPreimage { row, app })
    }

    async fn commit(
        &self,
        change: SubscriptionChange,
        receiving: Shared<DataLease>,
        deadline: Option<Instant>,
    ) -> NGResult<i32> {
        Change::submit(&self.writer, change, receiving, deadline).await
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
