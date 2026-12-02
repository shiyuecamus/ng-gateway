mod read;

use crate::persistence::{
    integer_enum::{OsArch as StoredOsArch, OsType as StoredOsType},
    plugin::{ActiveModel, Column as PluginColumn, Entity as Plugin, Model as PluginModel},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::plugin::{NewPlugin, PluginArtifact},
    enums::common::{OsArch, OsType},
    error::{storage::StorageError, StorageResult},
    ports::{
        plugin_read::{
            PluginArtifactReader, PluginRead, PluginReadError, PluginReader, PluginRows,
        },
        plugin_registration::PluginRegistrationStore,
    },
    web::input::RequestInput,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder,
};

/// Use the original installed pool for plugin reads and registration.
pub(crate) struct InstalledPluginCatalog {
    db: DatabaseConnection,
}

impl InstalledPluginCatalog {
    /// Bind the catalogue to the installed storage owner.
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    fn project_artifact(row: PluginModel) -> PluginArtifact {
        PluginArtifact {
            id: row.id,
            plugin_type: row.plugin_type,
            source: row.source.into(),
            version: row.version,
            boot_contract: row.boot_contract,
            sdk_version: row.sdk_version,
            os_type: row.os_type.into(),
            os_arch: row.os_arch.into(),
            size: row.size,
            path: row.path,
            checksum: row.checksum,
        }
    }
}

#[async_trait]
impl PluginArtifactReader for InstalledPluginCatalog {
    async fn artifact(&self, id: i32) -> StorageResult<Option<PluginArtifact>> {
        let row = Plugin::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(row.map(Self::project_artifact))
    }

    async fn metadata(&self, id: i32) -> StorageResult<Option<serde_json::Value>> {
        let row = Plugin::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(row.map(|row| row.metadata))
    }

    async fn platform_artifacts(
        &self,
        os_type: OsType,
        os_arch: OsArch,
    ) -> StorageResult<Vec<PluginArtifact>> {
        let rows = Plugin::find()
            .filter(PluginColumn::OsType.eq(StoredOsType::from(os_type)))
            .filter(PluginColumn::OsArch.eq(StoredOsArch::from(os_arch)))
            .order_by_asc(PluginColumn::Id)
            .all(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(rows.into_iter().map(Self::project_artifact).collect())
    }
}

#[async_trait(?Send)]
impl PluginReader for InstalledPluginCatalog {
    async fn read(
        &self,
        selection: PluginRead,
        receiving: &RequestInput<()>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn PluginRows),
    ) -> Result<bool, PluginReadError> {
        let receiving = receiving.storage_credit();
        let snapshot = match selection {
            PluginRead::Page(query) => {
                Some(read::PluginSnapshot::page(&self.db, query, receiving).await?)
            }
            PluginRead::List => Some(read::PluginSnapshot::list(&self.db, receiving).await?),
            PluginRead::Detail(id) => read::PluginSnapshot::detail(&self.db, id, receiving).await?,
        };
        let Some(snapshot) = snapshot else {
            return Ok(false);
        };
        consume(&snapshot);
        Ok(true)
    }
}

#[async_trait]
impl PluginRegistrationStore for InstalledPluginCatalog {
    async fn has_version(&self, plugin_type: &str, version: &str) -> StorageResult<bool> {
        let count = Plugin::find()
            .filter(PluginColumn::PluginType.eq(plugin_type))
            .filter(PluginColumn::Version.eq(version))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(count > 0)
    }

    async fn register(&self, plugin: NewPlugin) -> StorageResult<i32> {
        Ok(ActiveModel::from(plugin)
            .insert(&self.db)
            .await
            .map_err(StorageError::database)?
            .id)
    }

    async fn remove(&self, id: i32) -> StorageResult<()> {
        Plugin::delete_by_id(id)
            .exec(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(())
    }
}
