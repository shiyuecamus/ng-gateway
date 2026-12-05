//! Driver registration and guarded removal on the installed single writer.

use super::{
    mutation, Driver, DriverActiveModel, DriverColumn, DriverMutationError, DriverRepository,
};
use crate::{
    persistence::{begin_writer, integer_enum::SourceType},
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::driver::{DriverInfo, NewDriver},
    error::{storage::StorageError, NGError, NGResult},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter};

pub(super) struct Register {
    pub(super) _input: ByteLease,
    pub(super) driver: NewDriver,
    pub(super) receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for Register {
    type Output = BackingOwner<DriverInfo, ByteLease>;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let tx = begin_writer(db).await?;
        let result = async {
            if Driver::find()
                .filter(DriverColumn::DriverType.eq(self.driver.driver_type.as_str()))
                .filter(DriverColumn::Version.eq(self.driver.version.as_str()))
                .count(&tx)
                .await
                .map_err(StorageError::database)?
                != 0
            {
                return Err(NGError::ConfigurationConflict(
                    "driver type and version are already registered".into(),
                ));
            }
            mutation::create(DriverActiveModel::from(self.driver), &tx, &self.receiving)
                .await
                .map(|row| row.map(DriverInfo::from))
                .map_err(|error| error.into_received_error(&self.receiving))
        }
        .await;
        commit.conclude(tx, result).await
    }
}

pub(super) struct Remove {
    pub(super) id: i32,
    pub(super) receiving: Shared<DataLease>,
}

impl Remove {
    pub(super) fn admission() -> WriteAdmission {
        WriteAdmission {
            class: WriteClass::Application,
            bytes: size_of::<Self>(),
            work: 1,
            deadline: None,
        }
    }
}

#[async_trait]
impl WriteCommand for Remove {
    type Output = Option<BackingOwner<String, ByteLease>>;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let tx = begin_writer(db).await?;
        let result = match DriverRepository::delete(self.id, &tx, &self.receiving, |row| {
            if row.source == SourceType::BuiltIn {
                return Err(DriverMutationError::BuiltIn(self.id));
            }
            Ok(row.map(|driver| driver.path))
        })
        .await
        {
            Ok(path) => Ok(Some(path)),
            Err(DriverMutationError::NotFound(_)) => Ok(None),
            Err(error) => Err(error.into_received_error(&self.receiving)),
        };
        commit.conclude(tx, result).await
    }
}
