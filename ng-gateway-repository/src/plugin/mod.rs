use serde_json::Value;
mod read;
mod registration;

use crate::{
    artifact_journal::{self, PublicationAuthority, Role},
    persistence::{
        artifact_catalog,
        integer_enum::{OsArch as StoredOsArch, OsType as StoredOsType},
        plugin::{ActiveModel, Column as PluginColumn, Entity as Plugin, Model as PluginModel},
    },
    plugin::{
        read::PluginSnapshot,
        registration::{Register, Remove},
    },
    writer::{input as writer_input, SqliteWriter},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::plugin::{NewPlugin, PluginArtifact},
    enums::common::{OsArch, OsType},
    error::{storage::StorageError, NGResult, StorageResult},
    ports::{
        artifact_publication::{ArtifactPublication, PendingPublication},
        plugin_read::{
            PluginArtifactReader, PluginRead, PluginReadError, PluginReader, PluginRows,
        },
        plugin_registration::PluginRegistrationStore,
    },
    web::input::RequestInput,
};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect,
};

use std::{path::Path, sync::Arc};

/// Reads share the installed pool; mutations enter its dedicated writer.
pub(crate) struct InstalledPluginCatalog {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
    artifact_authority: PublicationAuthority,
}

impl InstalledPluginCatalog {
    /// Bind the catalogue to the installed storage owner.
    pub(crate) fn new(
        db: DatabaseConnection,
        writer: Arc<SqliteWriter>,
        artifact_authority: PublicationAuthority,
    ) -> Self {
        Self {
            db,
            writer,
            artifact_authority,
        }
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

    async fn metadata(&self, id: i32) -> StorageResult<Option<Value>> {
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
                Some(PluginSnapshot::page(&self.db, query, receiving).await?)
            }
            PluginRead::List => Some(PluginSnapshot::list(&self.db, receiving).await?),
            PluginRead::Detail(id) => PluginSnapshot::detail(&self.db, id, receiving).await?,
        };
        let Some(snapshot) = snapshot else {
            return Ok(false);
        };
        consume(&snapshot);
        Ok(true)
    }
}

#[async_trait]
impl ArtifactPublication for InstalledPluginCatalog {
    async fn prepare_publication(
        &self,
        temporary: &Path,
        target: &Path,
        digest: &str,
    ) -> NGResult<Box<dyn PendingPublication>> {
        artifact_journal::prepare(
            &self.db,
            &self.artifact_authority,
            Role::Plugin,
            temporary,
            target,
            digest,
        )
        .await
    }
}

#[async_trait]
impl PluginRegistrationStore for InstalledPluginCatalog {
    async fn registered_artifact(&self, path: &str, checksum: &str) -> StorageResult<Option<i32>> {
        let rows = Plugin::find()
            .select_only()
            .column(PluginColumn::Id)
            .filter(PluginColumn::Path.eq(path))
            .filter(PluginColumn::Checksum.eq(checksum))
            .limit(2)
            .into_tuple::<i32>()
            .all(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(match rows.as_slice() {
            [id] => Some(*id),
            _ => None,
        })
    }
    async fn has_version(&self, plugin_type: &str, version: &str) -> StorageResult<bool> {
        let count = Plugin::find()
            .filter(PluginColumn::PluginType.eq(plugin_type))
            .filter(PluginColumn::Version.eq(version))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?;
        Ok(count > 0)
    }

    async fn register(&self, plugin: NewPlugin) -> NGResult<i32> {
        let cost =
            artifact_catalog::registration_cost(&plugin, self.writer.application_work_limit())?;
        self.writer
            .submit(cost, || {
                let input = self.writer.retain_input(cost.bytes)?;
                let mut definition = plugin;
                writer_input::compact_numbers(&mut definition.metadata);
                Ok(Register {
                    _input: input,
                    plugin: definition,
                })
            })
            .await
    }

    async fn remove(&self, id: i32) -> NGResult<String> {
        self.writer
            .submit(Remove::admission(), || Ok(registration::Remove(id)))
            .await
    }
}
