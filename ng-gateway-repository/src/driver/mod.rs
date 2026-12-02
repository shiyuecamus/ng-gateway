mod mutation;
mod read;

use crate::{
    control_authority::ControlAuthorityRepository,
    control_operation::ControlError,
    persistence::{
        channel::{Column as ChannelColumn, Entity as Channel},
        device::Entity as Device,
        driver::{
            ActiveModel as DriverActiveModel, Column as DriverColumn, Entity as Driver,
            Model as DriverModel,
        },
        integer_enum::{OsArch as StoredOsArch, OsType as StoredOsType},
    },
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::{
        control::ControlCapacity,
        driver::{
            DriverArtifactIdentity, DriverArtifactIdentityError, DriverInfo, NewDriver,
            StartupDriver,
        },
    },
    enums::common::{EntityType, OsArch, OsType},
    error::{storage::StorageError, NGError, NGResult, StorageResult},
    ports::{
        driver_read::{DriverRead, DriverReadError, DriverReader, DriverRows},
        driver_registration::{DriverArtifactReader, DriverInstallation, DriverRegistrationStore},
        driver_template::{DriverTemplateReader, DriverTemplateSource},
    },
    web::input::RequestInput,
};
use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use read::DriverSnapshot;
use sea_orm::{
    ActiveValue, ColumnTrait, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, TransactionTrait,
};

/// Retains the installed pool for driver records and their template metadata.
pub(crate) struct InstalledDriverCatalog {
    db: DatabaseConnection,
}

impl InstalledDriverCatalog {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

#[async_trait]
impl DriverTemplateReader for InstalledDriverCatalog {
    async fn template_source(&self, id: i32) -> StorageResult<Option<DriverTemplateSource>> {
        let row = Driver::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(row.map(|row| DriverTemplateSource {
            driver_type: row.driver_type,
            version: row.version,
            boot_contract: row.boot_contract,
            metadata: row.metadata,
        }))
    }

    async fn channel_template(&self, id: i32) -> StorageResult<DriverTemplateSource> {
        let channel = Channel::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| StorageError::EntityNotFound(EntityType::Channel.to_string()))?;
        self.template_source(channel.driver_id)
            .await?
            .ok_or_else(|| StorageError::EntityNotFound(EntityType::Driver.to_string()))
    }

    async fn device_template(&self, id: i32) -> StorageResult<DriverTemplateSource> {
        let device = Device::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| StorageError::EntityNotFound(EntityType::Device.to_string()))?;
        self.channel_template(device.channel_id).await
    }
}

#[async_trait(?Send)]
impl DriverReader for InstalledDriverCatalog {
    async fn is_referenced(&self, id: i32) -> StorageResult<bool> {
        let count = Channel::find()
            .filter(ChannelColumn::DriverId.eq(id))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(count > 0)
    }

    async fn read(
        &self,
        selection: DriverRead,
        request: &RequestInput<()>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn DriverRows),
    ) -> Result<bool, DriverReadError> {
        let receiving = request.storage_credit();
        let snapshot = match selection {
            DriverRead::Page(query) => DriverSnapshot::page(&self.db, query, receiving).await?,
            DriverRead::List => DriverSnapshot::list(&self.db, receiving).await?,
            DriverRead::Detail(id) => {
                match DriverSnapshot::detail(&self.db, id, receiving).await? {
                    Some(snapshot) => snapshot,
                    None => return Ok(false),
                }
            }
        };
        consume(&snapshot);
        Ok(true)
    }
}

#[async_trait]
impl DriverArtifactReader for InstalledDriverCatalog {
    async fn startup(
        &self,
        os_type: BinaryOsType,
        os_arch: BinaryArch,
    ) -> StorageResult<Vec<StartupDriver>> {
        // Decode every field before handing rows to the loader, preserving storage failures.
        let drivers = Driver::find()
            .filter(DriverColumn::OsType.eq(StoredOsType::from(OsType::from(os_type))))
            .filter(DriverColumn::OsArch.eq(StoredOsArch::from(OsArch::from(os_arch))))
            .order_by_asc(DriverColumn::Id)
            .all(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(drivers
            .into_iter()
            .map(|driver| StartupDriver {
                id: driver.id,
                path: driver.path,
                source: driver.source.into(),
                identity: DriverArtifactIdentity {
                    checksum: driver.checksum,
                    driver_type: driver.driver_type,
                    version: driver.version,
                    boot_contract: driver.boot_contract,
                    sdk_version: driver.sdk_version,
                    os_type: driver.os_type.into(),
                    os_arch: driver.os_arch.into(),
                    size: driver.size,
                },
            })
            .collect())
    }

    async fn driver_installation(
        &self,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<DriverInstallation>> {
        let Some(record) = DriverRepository::read_by_id(&self.db, id, receiving).await? else {
            return Ok(None);
        };
        let bytes = [
            &record.checksum,
            &record.driver_type,
            &record.version,
            &record.boot_contract,
            &record.sdk_version,
        ]
        .into_iter()
        .try_fold(0usize, |bytes, text| bytes.checked_add(text.len()))
        .ok_or(NGError::DataAdmission)?;
        let credit = receiving
            .budget()
            .reserve(bytes)
            .ok_or(NGError::DataAdmission)?;
        let identity = DriverArtifactIdentity::try_from(&*record).map_err(|error| {
            receiving
                .format(format_args!("{error}"))
                .map(NGError::ConfigurationError)
                .unwrap_or(NGError::DataAdmission)
        })?;
        Ok(Some(DriverInstallation {
            record: record.map(DriverInfo::from),
            identity: BackingOwner::new(identity, credit),
        }))
    }
}

#[async_trait]
impl DriverRegistrationStore for InstalledDriverCatalog {
    async fn has_version(&self, driver_type: &str, version: &str) -> StorageResult<bool> {
        let count = Driver::find()
            .filter(DriverColumn::DriverType.eq(driver_type))
            .filter(DriverColumn::Version.eq(version))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(count > 0)
    }

    async fn register(
        &self,
        driver: NewDriver,
        receiving: &Shared<DataLease>,
    ) -> NGResult<BackingOwner<DriverInfo, ByteLease>> {
        mutation::create(DriverActiveModel::from(driver), &self.db, receiving)
            .await
            .map(|inserted| inserted.map(DriverInfo::from))
            .map_err(|error| error.into_received_error(receiving))
    }

    async fn remove(
        &self,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<BackingOwner<String, ByteLease>>> {
        if DriverRepository::read_by_id(&self.db, id, receiving)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        let transaction = self.db.begin().await.map_err(StorageError::database)?;
        let artifact = DriverRepository::delete(id, &transaction, receiving, |record| {
            record.map(|record| record.path)
        })
        .await
        .map_err(|error| error.into_received_error(receiving))?;
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(Some(artifact))
    }
}

/// Repository for driver operations
pub(crate) struct DriverRepository;

impl DriverRepository {
    /// Receive the complete persisted driver before callers validate its artifact identity.
    pub(crate) async fn read_by_id(
        db: &DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<DriverModel, ByteLease>>, DriverReadError> {
        let Some(snapshot) = DriverSnapshot::detail(db, id, receiving).await? else {
            return Ok(None);
        };
        let value = snapshot
            .rows()
            .next()
            .ok_or_else(|| {
                StorageError::database(DbErr::Type("driver detail snapshot lost its row".into()))
            })?
            .receive()?;
        Ok(Some(value))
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
    pub(crate) async fn delete<T>(
        id: i32,
        transaction: &DatabaseTransaction,
        receiving: &Shared<DataLease>,
        select: impl FnOnce(BackingOwner<DriverModel, ByteLease>) -> T,
    ) -> Result<T, DriverMutationError> {
        ControlAuthorityRepository::guard_driver_mutation(transaction, id, receiving).await?;
        let record = Self::read_transaction(transaction, id, receiving)
            .await?
            .ok_or(DriverMutationError::NotFound(id))?;
        let result = select(record);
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
        Ok(result)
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
    pub fn into_received_error(self, receiving: &DataLease) -> ng_gateway_domain::error::NGError {
        match self {
            Self::Control(error) => error.into_received_error(receiving),
            Self::Database(error) => StorageError::database(error).into(),
            error => {
                let make: fn(String) -> ng_gateway_domain::error::NGError =
                    if matches!(error, Self::InUse(_)) {
                        ng_gateway_domain::error::NGError::ConfigurationConflict
                    } else {
                        ng_gateway_domain::error::NGError::ConfigurationError
                    };
                match receiving.format(format_args!("{error}")) {
                    Ok(message) => make(message),
                    Err(_) => ng_gateway_domain::error::NGError::DataAdmission,
                }
            }
        }
    }
}

impl From<DriverMutationError> for ng_gateway_domain::error::NGError {
    fn from(error: DriverMutationError) -> Self {
        match error {
            DriverMutationError::Control(error) => error.into(),
            DriverMutationError::InUse(_) => Self::ConfigurationConflict(error.to_string()),
            DriverMutationError::Database(error) => StorageError::database(error).into(),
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
