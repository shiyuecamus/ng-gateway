mod mutation;
pub mod read;

use crate::{
    control_authority::ControlAuthorityRepository, control_operation::ControlError,
    get_db_connection,
};
use ng_gateway_error::{storage::StorageError, StorageResult};
use ng_gateway_models::{
    domain::{
        control::ControlCapacity,
        driver::{DriverArtifactIdentityError, DriverPageParams},
    },
    entities::{
        channel::Entity as Channel,
        device::Entity as Device,
        driver::{
            ActiveModel as DriverActiveModel, Column as DriverColumn, Entity as Driver,
            Model as DriverModel,
        },
    },
    enums::common::{EntityType, OsArch, OsType},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
};

/// Repository for driver operations
pub struct DriverRepository;

impl DriverRepository {
    /// Receive the complete persisted driver before callers validate its artifact identity.
    pub async fn read_by_id(
        db: &DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<DriverModel, ByteLease>>, read::ReadError> {
        let Some(snapshot) = read::DriverSnapshot::detail(db.clone(), id, receiving).await? else {
            return Ok(None);
        };
        let value = snapshot
            .rows()
            .next()
            .ok_or_else(|| DbErr::Type("driver detail snapshot lost its row".into()))?
            .receive()?;
        Ok(Some(value))
    }

    /// Insert on the original pool and return a complete independently owned native model.
    pub async fn create(
        driver: DriverActiveModel,
        db: &DatabaseConnection,
        receiving: &Shared<DataLease>,
    ) -> Result<BackingOwner<DriverModel, ByteLease>, DriverMutationError> {
        mutation::create(driver, db, receiving).await
    }

    /// Update within the lifecycle owner's transaction, freezing every physical alias.
    pub async fn update(
        driver: DriverActiveModel,
        transaction: &DatabaseTransaction,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<DriverModel, DriverMutationError> {
        let id = match &driver.id {
            ActiveValue::Set(id) | ActiveValue::Unchanged(id) => *id,
            ActiveValue::NotSet => return Err(DriverMutationError::MissingId),
        };
        let routes =
            ControlAuthorityRepository::guard_driver_mutation(transaction, id, receiving).await?;
        let previous = Self::read_transaction(transaction, id, receiving)
            .await?
            .ok_or(DriverMutationError::NotFound(id))?;
        let artifact = mutation::artifact(&driver, &previous, receiving)?;
        artifact.validate()?;
        drop(artifact);
        drop(previous);
        let updated = mutation::update(driver, transaction, receiving).await?;
        ControlAuthorityRepository::invalidate_changed_configuration_routes(
            transaction,
            &routes,
            "system:driver-lifecycle",
            limits,
            receiving,
        )
        .await?;
        updated
            .transfer(receiving)
            .map_err(|_| DriverMutationError::Control(ControlError::ReceivingCapacity))
    }

    /// Deletion cannot race a channel association or erase an unresolved physical route.
    /// File/library lifecycle remains the caller's responsibility outside this DB transaction.
    pub async fn delete(
        id: i32,
        transaction: &DatabaseTransaction,
        receiving: &Shared<DataLease>,
    ) -> Result<(), DriverMutationError> {
        ControlAuthorityRepository::guard_driver_mutation(transaction, id, receiving).await?;
        if Self::read_transaction(transaction, id, receiving)
            .await?
            .is_none()
        {
            return Err(DriverMutationError::NotFound(id));
        }
        let mut args = crate::control_operation::native::AuditArguments::new(receiving)?;
        args.int(id)?;
        let channel = args
            .one(
                transaction,
                "SELECT id FROM channel WHERE driver_id=? LIMIT 1",
            )
            .await
            .map_err(mutation::native_error)?;
        if channel
            .map(|row| row.try_get::<i32>("", "id"))
            .transpose()?
            .is_some()
        {
            return Err(DriverMutationError::InUse(id));
        }
        let mut args = crate::control_operation::native::AuditArguments::new(receiving)?;
        args.int(id)?;
        let deleted = args
            .execute(transaction, "DELETE FROM driver WHERE id=?")
            .await
            .map_err(mutation::native_error)?;
        if deleted != 1 {
            return Err(DriverMutationError::NotFound(id));
        }
        Ok(())
    }

    /// Capture the selected page under its original receiving owner.
    pub async fn page(
        params: DriverPageParams,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<read::DriverSnapshot, read::ReadError> {
        read::DriverSnapshot::page(get_db_connection().await?, params, receiving).await
    }

    /// Find driver by ID
    pub async fn find_by_id<C: ConnectionTrait>(
        db: &C,
        id: i32,
    ) -> StorageResult<Option<DriverModel>> {
        Ok(Driver::find_by_id(id).one(db).await?)
    }

    /// Resolve a channel's template source on one explicitly selected database.
    pub async fn for_channel<C: ConnectionTrait>(db: &C, id: i32) -> StorageResult<DriverModel> {
        let channel = Channel::find_by_id(id)
            .one(db)
            .await?
            .ok_or_else(|| StorageError::EntityNotFound(EntityType::Channel.to_string()))?;
        Self::find_by_id(db, channel.driver_id)
            .await?
            .ok_or_else(|| StorageError::EntityNotFound(EntityType::Driver.to_string()))
    }

    /// Resolve a device's template source without activating a driver or configuration.
    pub async fn for_device<C: ConnectionTrait>(db: &C, id: i32) -> StorageResult<DriverModel> {
        let device = Device::find_by_id(id)
            .one(db)
            .await?
            .ok_or_else(|| StorageError::EntityNotFound(EntityType::Device.to_string()))?;
        Self::for_channel(db, device.channel_id).await
    }

    /// Capture one info row; absence remains distinct from persisted decode errors.
    pub async fn detail(
        id: i32,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<Option<read::DriverSnapshot>, read::ReadError> {
        read::DriverSnapshot::detail(get_db_connection().await?, id, receiving).await
    }

    /// Capture every info row in the original id-ascending order.
    pub async fn list(
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<read::DriverSnapshot, read::ReadError> {
        read::DriverSnapshot::list(get_db_connection().await?, receiving).await
    }

    /// Find drivers by driver type
    pub async fn find_by_driver_type(driver_type: &str) -> StorageResult<Vec<DriverModel>> {
        let db = get_db_connection().await?;
        Ok(Driver::find()
            .filter(DriverColumn::DriverType.eq(driver_type))
            .order_by_asc(DriverColumn::Id)
            .all(&db)
            .await?)
    }

    /// Find drivers by (os_type, os_arch)
    pub async fn find_by_platform<C>(
        os_type: OsType,
        os_arch: OsArch,
        db: Option<&C>,
    ) -> StorageResult<Vec<DriverModel>>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(Driver::find()
                .filter(DriverColumn::OsType.eq(os_type))
                .filter(DriverColumn::OsArch.eq(os_arch))
                .order_by_asc(DriverColumn::Id)
                .all(conn)
                .await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(Driver::find()
                    .filter(DriverColumn::OsType.eq(os_type))
                    .filter(DriverColumn::OsArch.eq(os_arch))
                    .order_by_asc(DriverColumn::Id)
                    .all(&conn)
                    .await?)
            }
        }
    }

    /// Find by path (absolute path match)
    pub async fn find_by_path(path: &str) -> StorageResult<Vec<DriverModel>> {
        let db = get_db_connection().await?;
        Ok(Driver::find()
            .filter(DriverColumn::Path.eq(path))
            .order_by_asc(DriverColumn::Id)
            .all(&db)
            .await?)
    }

    /// Find by checksum (exact match)
    pub async fn find_by_checksum(checksum: &str) -> StorageResult<Vec<DriverModel>> {
        let db = get_db_connection().await?;
        Ok(Driver::find()
            .filter(DriverColumn::Checksum.eq(checksum))
            .order_by_asc(DriverColumn::Id)
            .all(&db)
            .await?)
    }

    /// Check if a driver with the same (driver_type, version) exists
    pub async fn exists_by_type_and_version(
        driver_type: &str,
        version: &str,
    ) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        let count = Driver::find()
            .filter(DriverColumn::DriverType.eq(driver_type))
            .filter(DriverColumn::Version.eq(version))
            .count(&db)
            .await?;
        Ok(count > 0)
    }

    /// Check if a driver with the same (driver_type, version) exists, excluding the given ID
    pub async fn exists_by_type_and_version_exclude_id(
        id: i32,
        driver_type: &str,
        version: &str,
    ) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        let count = Driver::find()
            .filter(DriverColumn::Id.ne(id))
            .filter(DriverColumn::DriverType.eq(driver_type))
            .filter(DriverColumn::Version.eq(version))
            .count(&db)
            .await?;
        Ok(count > 0)
    }

    /// Check if driver exists by ID
    pub async fn exists_by_id(id: i32) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        Ok(Driver::find_by_id(id).count(&db).await? > 0)
    }
}

/// Physical-control conflicts remain typed rather than inferred from SQLite error text.
#[derive(Debug, thiserror::Error)]
pub enum DriverMutationError {
    #[error(transparent)]
    Database(#[from] DbErr),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Artifact(#[from] DriverArtifactIdentityError),
    #[error("driver mutation requires an explicit persisted id")]
    MissingId,
    /// The pooled INSERT completed; its row remains visible and must never be auto-replayed.
    #[error("driver INSERT committed as row {0}, but receiving its complete model was refused")]
    CommittedResultReceiving(i64),
    #[error("driver {0} does not exist")]
    NotFound(i32),
    #[error("driver {0} still has configured channels")]
    InUse(i32),
}

impl DriverMutationError {
    /// Retain artifact-refresh diagnostic copies in the caller's original receiving domain.
    pub fn into_received_error(self, receiving: &DataLease) -> ng_gateway_error::NGError {
        match self {
            Self::Control(error) => error.into_received_error(receiving),
            Self::Database(error) => error.into(),
            error => {
                let make: fn(String) -> ng_gateway_error::NGError =
                    if matches!(error, Self::InUse(_)) {
                        ng_gateway_error::NGError::ConfigurationConflict
                    } else {
                        ng_gateway_error::NGError::ConfigurationError
                    };
                match receiving.format(format_args!("{error}")) {
                    Ok(message) => make(message),
                    Err(_) => ng_gateway_error::NGError::DataAdmission,
                }
            }
        }
    }
}

impl From<DriverMutationError> for ng_gateway_error::NGError {
    fn from(error: DriverMutationError) -> Self {
        match error {
            DriverMutationError::Control(error) => error.into(),
            DriverMutationError::InUse(_) => Self::ConfigurationConflict(error.to_string()),
            DriverMutationError::Database(error) => error.into(),
            error => Self::ConfigurationError(error.to_string()),
        }
    }
}

/// Only Set fields participate in SeaORM UPDATE; Unchanged and NotSet keep stored identity.
fn changed_value<'a, T>(proposed: &'a ActiveValue<T>, stored: &'a T) -> &'a T
where
    T: Into<sea_orm::Value>,
{
    match proposed {
        ActiveValue::Set(value) => value,
        _ => stored,
    }
}
