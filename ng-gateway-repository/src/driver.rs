use crate::{
    control_authority::ControlAuthorityRepository, control_operation::ControlError,
    get_db_connection,
};
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    domain::{
        control::ControlCapacity,
        driver::{DriverArtifactIdentity, DriverArtifactIdentityError},
        prelude::{DriverInfo, DriverPageParams, PageResult},
    },
    entities::driver::{
        ActiveModel as DriverActiveModel, Column as DriverColumn, Entity as Driver,
        Model as DriverModel,
    },
    enums::common::{OsArch, OsType},
};
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr,
    EntityTrait, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
};

/// Repository for driver operations
pub struct DriverRepository;

impl DriverRepository {
    /// Create new driver
    pub async fn create<C>(driver: DriverActiveModel, db: Option<&C>) -> StorageResult<DriverModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(driver.insert(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(driver.insert(&conn).await?)
            }
        }
    }

    /// Update within the lifecycle owner's transaction, freezing every physical alias.
    pub async fn update(
        driver: DriverActiveModel,
        transaction: &DatabaseTransaction,
        limits: &ControlCapacity,
    ) -> Result<DriverModel, DriverMutationError> {
        let id = match &driver.id {
            ActiveValue::Set(id) | ActiveValue::Unchanged(id) => *id,
            ActiveValue::NotSet => return Err(DriverMutationError::MissingId),
        };
        let routes = ControlAuthorityRepository::guard_driver_mutation(transaction, id).await?;
        let previous = Driver::find_by_id(id)
            .one(transaction)
            .await?
            .ok_or(DriverMutationError::NotFound(id))?;
        let artifact = DriverArtifactIdentity {
            checksum: changed_value(&driver.checksum, &previous.checksum).clone(),
            driver_type: changed_value(&driver.driver_type, &previous.driver_type).clone(),
            version: changed_value(&driver.version, &previous.version).clone(),
            boot_contract: changed_value(&driver.boot_contract, &previous.boot_contract).clone(),
            sdk_version: changed_value(&driver.sdk_version, &previous.sdk_version).clone(),
            os_type: *changed_value(&driver.os_type, &previous.os_type),
            os_arch: *changed_value(&driver.os_arch, &previous.os_arch),
            size: *changed_value(&driver.size, &previous.size),
        };
        artifact.validate()?;
        let updated = driver.update(transaction).await?;
        ControlAuthorityRepository::invalidate_changed_configuration_routes(
            transaction,
            &routes,
            "system:driver-lifecycle",
            limits,
        )
        .await?;
        Ok(updated)
    }

    /// Deletion cannot race a channel association or erase an unresolved physical route.
    /// File/library lifecycle remains the caller's responsibility outside this DB transaction.
    pub async fn delete(
        id: i32,
        transaction: &DatabaseTransaction,
    ) -> Result<(), DriverMutationError> {
        ControlAuthorityRepository::guard_driver_mutation(transaction, id).await?;
        if Driver::find_by_id(id).one(transaction).await?.is_none() {
            return Err(DriverMutationError::NotFound(id));
        }
        if ng_gateway_models::entities::channel::Entity::find()
            .select_only()
            .column(ng_gateway_models::entities::channel::Column::Id)
            .filter(ng_gateway_models::entities::channel::Column::DriverId.eq(id))
            .into_tuple::<i32>()
            .one(transaction)
            .await?
            .is_some()
        {
            return Err(DriverMutationError::InUse(id));
        }
        let deleted = Driver::delete_by_id(id).exec(transaction).await?;
        if deleted.rows_affected != 1 {
            return Err(DriverMutationError::NotFound(id));
        }
        Ok(())
    }

    /// Paginate drivers with optional filters
    pub async fn page(params: DriverPageParams) -> StorageResult<PageResult<DriverInfo>> {
        let db = get_db_connection().await?;

        let query = Driver::find()
            .apply_if(params.name.as_ref(), |q, name| {
                q.filter(DriverColumn::Name.like(format!("%{name}%")))
            })
            .apply_if(params.driver_type.as_ref(), |q, driver_type| {
                q.filter(DriverColumn::DriverType.like(format!("%{driver_type}%")))
            })
            .apply_if(params.version.as_ref(), |q, version| {
                q.filter(DriverColumn::Version.eq(version.clone()))
            })
            .apply_if(params.sdk_version.as_ref(), |q, sdk_version| {
                q.filter(DriverColumn::SdkVersion.eq(sdk_version.clone()))
            })
            .apply_if(params.os_type, |q, os_type| {
                q.filter(DriverColumn::OsType.eq(os_type))
            })
            .apply_if(params.os_arch, |q, os_arch| {
                q.filter(DriverColumn::OsArch.eq(os_arch))
            })
            .apply_if(params.source, |q, source| {
                q.filter(DriverColumn::Source.eq(source))
            })
            .order_by(DriverColumn::Id, Order::Asc);

        let (page, page_size) = (params.page.page.unwrap(), params.page.page_size.unwrap());
        let total = query.clone().count(&db).await?;
        let records = query
            .into_partial_model::<DriverInfo>()
            .paginate(&db, page_size as u64)
            .fetch_page((page - 1) as u64)
            .await?;

        Ok(PageResult {
            records,
            total,
            pages: ((total as f64) / (page_size as f64)).ceil() as u32,
            page,
            page_size,
        })
    }

    /// Find driver by ID
    pub async fn find_by_id<C: ConnectionTrait>(
        db: &C,
        id: i32,
    ) -> StorageResult<Option<DriverModel>> {
        Ok(Driver::find_by_id(id).one(db).await?)
    }

    /// Find driver info by ID (partial projection)
    pub async fn find_info_by_id(id: i32) -> StorageResult<Option<DriverInfo>> {
        let db = get_db_connection().await?;
        Ok(Driver::find_by_id(id)
            .into_partial_model::<DriverInfo>()
            .one(&db)
            .await?)
    }

    /// Find all drivers (as info projection)
    pub async fn find_all() -> StorageResult<Vec<DriverInfo>> {
        let db = get_db_connection().await?;
        Ok(Driver::find()
            .order_by_asc(DriverColumn::Id)
            .into_partial_model::<DriverInfo>()
            .all(&db)
            .await?)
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
    #[error("driver {0} does not exist")]
    NotFound(i32),
    #[error("driver {0} still has configured channels")]
    InUse(i32),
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
