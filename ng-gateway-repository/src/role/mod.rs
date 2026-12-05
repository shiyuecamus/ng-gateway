mod read;

use crate::persistence::role::{Column as RoleColumn, Entity as Role};
use async_trait::async_trait;
use ng_gateway_domain::{
    error::{storage::StorageError, StorageResult},
    ports::role::{
        RoleCodeConflicts, RoleCodeProbe, RoleReadError, RoleReader, RoleRows, RoleSelection,
    },
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use read::RoleSnapshot;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter};

/// Installed storage owner for complete role reads.
pub(crate) struct SqliteRoleReader {
    db: DatabaseConnection,
}

impl SqliteRoleReader {
    /// Bind to the same pool as the installed repository.
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

#[async_trait(?Send)]
impl RoleReader for SqliteRoleReader {
    async fn read(
        &self,
        selection: RoleSelection,
        receiving: &Shared<DataLease>,
        consume: &mut dyn for<'rows> FnMut(Option<&'rows dyn RoleRows>),
    ) -> Result<(), RoleReadError> {
        let snapshot = match selection {
            RoleSelection::List => Some(RoleSnapshot::list(&self.db, receiving).await?),
            RoleSelection::Page(query) => {
                Some(RoleSnapshot::page(&self.db, query, receiving).await?)
            }
            RoleSelection::Detail(id) => RoleSnapshot::detail(&self.db, id, receiving).await?,
            RoleSelection::Assigned(user_id) => {
                Some(RoleSnapshot::assigned(&self.db, user_id, receiving).await?)
            }
        };
        consume(snapshot.as_ref().map(|rows| rows as &dyn RoleRows));
        Ok(())
    }
}

#[async_trait(?Send)]
impl RoleCodeConflicts for SqliteRoleReader {
    async fn conflicts(&self, probe: RoleCodeProbe<'_>) -> StorageResult<bool> {
        let (query, code) = match probe {
            RoleCodeProbe::Create(code) => (Role::find(), code),
            RoleCodeProbe::Update { id, code } => {
                (Role::find().filter(RoleColumn::Id.ne(id)), code)
            }
        };
        Ok(query
            .filter(RoleColumn::Code.eq(code))
            .count(&self.db)
            .await
            .map_err(StorageError::database)?
            > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::RoleCodeProbe;
    use crate::{
        installation::SqliteRepository,
        persistence::role::{ActiveModel, Entity},
    };
    use ng_gateway_domain::{
        domain::role::{ChangeRoleStatus, NewRole, UpdateRole},
        enums::{common::Status, role::RoleType},
        error::storage::StorageError,
        lifecycle::installation::DatabaseOpen,
        settings::Sqlite,
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_test_support::sqlite::InstalledSqlite;
    use sea_orm::{
        ActiveModelTrait, ConnectionTrait, DatabaseBackend, EntityTrait, Statement,
        TransactionTrait,
    };
    use serde_json::Value;
    use std::error::Error;

    #[tokio::test]
    async fn checks_installed_role_codes() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let db_path = directory.path().join("roles.db");
        let settings = Sqlite {
            path: db_path.to_str().ok_or("invalid fixture path")?.into(),
            max_read_connections: 1,
            ..Sqlite::default()
        };
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let repository = SqliteRepository::open(
            &settings,
            original.into(),
            DatabaseOpen::InitializeEmpty([0x67; 32].into()),
        )
        .await?;
        let db = InstalledSqlite::fixture_connection(&settings).await?;
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "INSERT INTO role(id,name,code,type,status) VALUES(501,'Test role','ROLE_STORED',1,1)",
        ))
        .await?;
        let conflicts = repository.role_code_conflicts();
        assert!(
            conflicts
                .conflicts(RoleCodeProbe::Create("ROLE_STORED"))
                .await?
        );
        assert!(
            !conflicts
                .conflicts(RoleCodeProbe::Create("role_stored"))
                .await?
        );
        assert!(
            !conflicts
                .conflicts(RoleCodeProbe::Create("MISSING"))
                .await?
        );
        assert!(
            !conflicts
                .conflicts(RoleCodeProbe::Update {
                    id: 501,
                    code: "ROLE_STORED"
                })
                .await?
        );
        assert!(
            conflicts
                .conflicts(RoleCodeProbe::Update {
                    id: 502,
                    code: "ROLE_STORED"
                })
                .await?
        );
        drop(db);
        repository.close().await?;
        assert!(matches!(
            conflicts
                .conflicts(RoleCodeProbe::Create("ROLE_STORED"))
                .await,
            Err(StorageError::DBError(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn preserves_role_nullability() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let db_path = directory.path().join("role-mutation.db");
        let settings = Sqlite {
            path: db_path.to_str().ok_or("invalid fixture path")?.into(),
            max_read_connections: 1,
            ..Sqlite::default()
        };
        let original = ByteBudget::try_new(16 * 1024 * 1024)?;
        let repository = SqliteRepository::open(
            &settings,
            original.into(),
            DatabaseOpen::InitializeEmpty([0x69; 32].into()),
        )
        .await?;
        let db = InstalledSqlite::fixture_connection(&settings).await?;
        let transaction = db.begin().await?;
        let role = ActiveModel::from(NewRole {
            name: "Role mutation".into(),
            code: "ROLE_ORM_PRIVACY".into(),
            sort: None,
            r#type: RoleType::Custom,
            additional_info: None,
        })
        .insert(&transaction)
        .await?;
        assert_eq!(role.sort, Some(0));
        assert_eq!(role.additional_info, None);
        assert_eq!(Status::from(role.status), Status::Enabled);
        assert!(role.created_at.is_some());

        let update = UpdateRole {
            id: role.id,
            name: role.name.clone(),
            code: role.code.clone(),
            sort: Some(Some(19)),
            r#type: RoleType::Custom,
            additional_info: Some(Some(Value::Null)),
        };
        let written = ActiveModel::from(update.clone())
            .update(&transaction)
            .await?;
        assert_eq!(written.sort, Some(19));
        assert_eq!(written.additional_info, Some(Value::Null));

        let untouched = ActiveModel::from(UpdateRole {
            sort: None,
            additional_info: None,
            ..update.clone()
        })
        .update(&transaction)
        .await?;
        assert_eq!(untouched.sort, written.sort);
        assert_eq!(untouched.additional_info, written.additional_info);

        let cleared = ActiveModel::from(UpdateRole {
            sort: Some(None),
            additional_info: Some(None),
            ..update
        })
        .update(&transaction)
        .await?;
        assert_eq!(cleared.sort, None);
        assert_eq!(cleared.additional_info, None);

        let disabled = ActiveModel::from(ChangeRoleStatus {
            id: role.id,
            status: Status::Disabled,
        })
        .update(&transaction)
        .await?;
        assert_eq!(Status::from(disabled.status), Status::Disabled);
        assert_eq!(disabled.code, role.code);
        assert_eq!(disabled.created_at, role.created_at);

        transaction.rollback().await?;
        assert!(Entity::find_by_id(role.id).one(&db).await?.is_none());
        drop(db);
        repository.close().await?;
        Ok(())
    }
}
