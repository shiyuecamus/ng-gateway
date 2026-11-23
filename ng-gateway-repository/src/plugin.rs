pub mod read;

use crate::get_db_connection;
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    domain::plugin::PluginPageParams,
    entities::plugin::{
        ActiveModel as PluginActiveModel, Column as PluginColumn, Entity as Plugin,
        Model as PluginModel,
    },
    enums::common::{OsArch, OsType},
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder,
};

/// Repository for northward plugin operations
pub struct PluginRepository;

impl PluginRepository {
    /// Create new northward plugin
    pub async fn create<C>(plugin: PluginActiveModel, db: Option<&C>) -> StorageResult<PluginModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(plugin.insert(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(plugin.insert(&conn).await?)
            }
        }
    }

    /// Update existing northward plugin
    pub async fn update<C>(plugin: PluginActiveModel, db: Option<&C>) -> StorageResult<PluginModel>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(plugin.update(conn).await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(plugin.update(&conn).await?)
            }
        }
    }

    /// Delete northward plugin by ID
    pub async fn delete<C>(id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                Plugin::delete_by_id(id).exec(conn).await?;
            }
            None => {
                let conn = get_db_connection().await?;
                Plugin::delete_by_id(id).exec(&conn).await?;
            }
        }
        Ok(())
    }

    /// Receive complete plugin pages in the caller's original byte domain.
    pub async fn page(
        params: PluginPageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<read::PluginSnapshot, read::ReadError> {
        read::PluginSnapshot::page(get_db_connection().await?, params, receiving).await
    }

    /// Receive the complete original id-ordered plugin list.
    pub async fn list(
        receiving: &Shared<DataLease>,
    ) -> Result<read::PluginSnapshot, read::ReadError> {
        read::PluginSnapshot::list(get_db_connection().await?, receiving).await
    }

    /// Capture a complete plugin projection without conflating absent ids with decode errors.
    pub async fn detail(
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<read::PluginSnapshot>, read::ReadError> {
        read::PluginSnapshot::detail(get_db_connection().await?, id, receiving).await
    }

    /// Find northward plugin by ID
    pub async fn find_by_id(id: i32) -> StorageResult<Option<PluginModel>> {
        let db = get_db_connection().await?;
        Ok(Plugin::find_by_id(id).one(&db).await?)
    }

    /// Find northward plugins by plugin type
    pub async fn find_by_plugin_type(plugin_type: &str) -> StorageResult<Vec<PluginModel>> {
        let db = get_db_connection().await?;
        Ok(Plugin::find()
            .filter(PluginColumn::PluginType.eq(plugin_type))
            .order_by_asc(PluginColumn::Id)
            .all(&db)
            .await?)
    }

    /// Find northward plugins by (os_type, os_arch)
    pub async fn find_by_platform<C>(
        os_type: OsType,
        os_arch: OsArch,
        db: Option<&C>,
    ) -> StorageResult<Vec<PluginModel>>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => Ok(Plugin::find()
                .filter(PluginColumn::OsType.eq(os_type))
                .filter(PluginColumn::OsArch.eq(os_arch))
                .order_by_asc(PluginColumn::Id)
                .all(conn)
                .await?),
            None => {
                let conn = get_db_connection().await?;
                Ok(Plugin::find()
                    .filter(PluginColumn::OsType.eq(os_type))
                    .filter(PluginColumn::OsArch.eq(os_arch))
                    .order_by_asc(PluginColumn::Id)
                    .all(&conn)
                    .await?)
            }
        }
    }

    /// Find by path (absolute path match)
    pub async fn find_by_path(path: &str) -> StorageResult<Vec<PluginModel>> {
        let db = get_db_connection().await?;
        Ok(Plugin::find()
            .filter(PluginColumn::Path.eq(path))
            .order_by_asc(PluginColumn::Id)
            .all(&db)
            .await?)
    }

    /// Find by checksum (exact match)
    pub async fn find_by_checksum(checksum: &str) -> StorageResult<Vec<PluginModel>> {
        let db = get_db_connection().await?;
        Ok(Plugin::find()
            .filter(PluginColumn::Checksum.eq(checksum))
            .order_by_asc(PluginColumn::Id)
            .all(&db)
            .await?)
    }

    /// Check if a northward plugin with the same (plugin_type, version) exists
    pub async fn exists_by_type_and_version(
        plugin_type: &str,
        version: &str,
    ) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        let count = Plugin::find()
            .filter(PluginColumn::PluginType.eq(plugin_type))
            .filter(PluginColumn::Version.eq(version))
            .count(&db)
            .await?;
        Ok(count > 0)
    }

    /// Check if a northward plugin with the same (plugin_type, version) exists, excluding the given ID
    pub async fn exists_by_type_and_version_exclude_id(
        id: i32,
        plugin_type: &str,
        version: &str,
    ) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        let count = Plugin::find()
            .filter(PluginColumn::Id.ne(id))
            .filter(PluginColumn::PluginType.eq(plugin_type))
            .filter(PluginColumn::Version.eq(version))
            .count(&db)
            .await?;
        Ok(count > 0)
    }

    /// Check if northward plugin exists by ID
    pub async fn exists_by_id(id: i32) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        Ok(Plugin::find_by_id(id).count(&db).await? > 0)
    }
}
