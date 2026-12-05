//! Northward registration and reference-guarded removal on the installed writer.

use super::{ActiveModel, Plugin, PluginColumn};
use crate::{
    persistence::{
        app::{Column as AppColumn, Entity as App},
        begin_writer,
        integer_enum::SourceType,
    },
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::plugin::NewPlugin,
    error::{storage::StorageError, NGError, NGResult},
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QuerySelect,
};

pub(super) struct Register {
    pub(super) plugin: NewPlugin,
    pub(super) _input: ByteLease,
}

#[async_trait]
impl WriteCommand for Register {
    type Output = i32;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<i32> {
        let tx = begin_writer(db).await?;
        let result = async {
            if Plugin::find()
                .filter(PluginColumn::PluginType.eq(self.plugin.plugin_type.as_str()))
                .filter(PluginColumn::Version.eq(self.plugin.version.as_str()))
                .count(&tx)
                .await
                .map_err(StorageError::database)?
                != 0
            {
                return Err(NGError::ConfigurationConflict(
                    "plugin type and version are already registered".into(),
                ));
            }
            Ok(ActiveModel::from(self.plugin)
                .insert(&tx)
                .await
                .map_err(StorageError::database)?
                .id)
        }
        .await;
        commit.conclude(tx, result).await
    }
}

pub(super) struct Remove(pub(super) i32);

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
    type Output = String;
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<String> {
        let tx = begin_writer(db).await?;
        let result = async {
            let (source, path) = Plugin::find_by_id(self.0)
                .select_only()
                .column(PluginColumn::Source)
                .column(PluginColumn::Path)
                .into_tuple::<(i16, String)>()
                .one(&tx)
                .await
                .map_err(StorageError::database)?
                .ok_or_else(|| StorageError::EntityNotFound("plugin".into()))?;
            if source == SourceType::BuiltIn as i16
                || App::find()
                    .filter(AppColumn::PluginId.eq(self.0))
                    .count(&tx)
                    .await
                    .map_err(StorageError::database)?
                    != 0
            {
                return Err(NGError::ConfigurationConflict(
                    "built-in or referenced plugin cannot be removed".into(),
                ));
            }
            let deleted = Plugin::delete_by_id(self.0)
                .exec(&tx)
                .await
                .map_err(StorageError::database)?
                .rows_affected;
            if deleted != 1 {
                return Err(StorageError::UnexpectedMutationCount {
                    entity: "plugin",
                    expected: 1,
                    affected: deleted,
                }
                .into());
            }
            Ok(path)
        }
        .await;
        commit.conclude(tx, result).await
    }
}
