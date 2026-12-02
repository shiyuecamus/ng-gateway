//! Resolve management reads through the installation's original SQLite pool.

use crate::{
    channel::read::ChannelSnapshot,
    device::read::DeviceSnapshot,
    persistence::{
        channel::Entity as Channel,
        device::{Column as DeviceColumn, Entity as Device},
        point::{Column as PointColumn, Entity as Point},
    },
    point::read::PointSnapshot,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    error::{storage::StorageError, StorageResult},
    ports::{
        channel_read::{ChannelRead, ChannelReadReceiver},
        topology::{
            DeviceRead, DeviceRows, PointRead, PointRows, TopologyReadError, TopologyReader,
        },
    },
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_runtime::allocation::Buffer;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, QueryTrait, Statement,
};

pub(crate) struct SqliteTopologyReader {
    db: DatabaseConnection,
}

impl SqliteTopologyReader {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Query all rows before decoding IDs, as the original tuple selection did.
    async fn receive_ids(
        &self,
        query: Statement,
        receiving: &InputRetention,
    ) -> Result<RequestInput<Vec<i32>>, TopologyReadError> {
        let rows = self
            .db
            .query_all_raw(query)
            .await
            .map_err(StorageError::database)?;
        let context = receiving.clone().wrap(());
        let credit = receiving.storage_credit();
        let capacity = context
            .check()
            .and_then(|()| Buffer::try_with_capacity(credit.budget(), rows.len()));
        let Ok(mut ids) = capacity else {
            // The original selector decoded all IDs before the receiving copy could refuse.
            for row in rows {
                row.try_get_by_index::<i32>(0)
                    .map_err(StorageError::database)?;
            }
            return Err(TopologyReadError::Capacity);
        };
        for row in rows {
            let id = row
                .try_get_by_index::<i32>(0)
                .map_err(StorageError::database)?;
            ids.try_push_with(|| id)
                .map_err(|_| TopologyReadError::Capacity)?;
        }
        let ids = ids
            .transfer(credit)
            .map_err(|_| TopologyReadError::Capacity)?;
        context.check().map_err(|_| TopologyReadError::Capacity)?;
        Ok(context.map(|()| ids))
    }
}

#[async_trait(?Send)]
impl TopologyReader for SqliteTopologyReader {
    async fn read_channels(
        &self,
        selection: ChannelRead,
        receiving: &InputRetention,
        receiver: &mut dyn ChannelReadReceiver,
    ) -> Result<bool, TopologyReadError> {
        let credit = receiving.storage_credit();
        let db = self.db.clone();
        let snapshot = match selection {
            ChannelRead::Page(query) => Some(ChannelSnapshot::page(db, query, credit).await?),
            ChannelRead::List(sort) => Some(ChannelSnapshot::list(db, sort, credit).await?),
            ChannelRead::Detail(id) => ChannelSnapshot::detail(db, id, credit).await?,
        };
        if let Some(mut snapshot) = snapshot {
            receiver.receive(&mut snapshot).await;
            return Ok(true);
        }
        Ok(false)
    }

    async fn channel_exists(&self, id: i32) -> StorageResult<bool> {
        Ok(Channel::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?
            .is_some())
    }

    async fn read_devices(
        &self,
        selection: DeviceRead,
        receiving: &InputRetention,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn DeviceRows),
    ) -> Result<bool, TopologyReadError> {
        let credit = receiving.storage_credit();
        let db = self.db.clone();
        let snapshot = match selection {
            DeviceRead::Page(query) => Some(DeviceSnapshot::page(db, query, credit).await?),
            DeviceRead::Detail(id) => DeviceSnapshot::detail(db, id, credit).await?,
            DeviceRead::ByChannel(id, sort) => {
                Some(DeviceSnapshot::by_channel(db, id, sort, credit).await?)
            }
        };
        if let Some(snapshot) = snapshot {
            consume(&snapshot);
            return Ok(true);
        }
        Ok(false)
    }

    async fn read_points(
        &self,
        selection: PointRead,
        receiving: &InputRetention,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn PointRows),
    ) -> Result<bool, TopologyReadError> {
        let credit = receiving.storage_credit();
        let db = self.db.clone();
        let snapshot = match selection {
            PointRead::Page(query) => Some(PointSnapshot::page(db, query, credit).await?),
            PointRead::List => Some(PointSnapshot::list(db, credit).await?),
            PointRead::Detail(id) => PointSnapshot::detail(db, id, credit).await?,
        };
        if let Some(snapshot) = snapshot {
            consume(&snapshot);
            return Ok(true);
        }
        Ok(false)
    }

    async fn device_exists(&self, id: i32) -> StorageResult<bool> {
        Ok(Device::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?
            .is_some())
    }

    async fn device_ids(
        &self,
        channel: i32,
        receiving: &InputRetention,
    ) -> Result<RequestInput<Vec<i32>>, TopologyReadError> {
        let query = Device::find()
            .select_only()
            .column(DeviceColumn::Id)
            .filter(DeviceColumn::ChannelId.eq(channel))
            .order_by_asc(DeviceColumn::Id)
            .build(self.db.get_database_backend());
        self.receive_ids(query, receiving).await
    }

    async fn point_ids(
        &self,
        device: i32,
        receiving: &InputRetention,
    ) -> Result<RequestInput<Vec<i32>>, TopologyReadError> {
        let query = Point::find()
            .select_only()
            .column(PointColumn::Id)
            .filter(PointColumn::DeviceId.eq(device))
            .order_by_asc(PointColumn::Id)
            .build(self.db.get_database_backend());
        self.receive_ids(query, receiving).await
    }
}
