pub mod read;

use crate::get_db_connection;
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    domain::role::RolePageParams,
    entities::{
        role::{
            ActiveModel as RoleActiveModel, Column as RoleColumn, Entity as Role,
            Model as RoleModel,
        },
        user::{Entity as User, Model as UserModel},
    },
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter,
};

pub struct RoleRepository;

impl RoleRepository {
    pub async fn create<C>(role: RoleActiveModel, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let _ = role.insert(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = role.insert(&db).await?;
            }
        }
        Ok(())
    }

    pub async fn update<C>(role: RoleActiveModel, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let _ = role.update(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = role.update(&db).await?;
            }
        }
        Ok(())
    }

    pub async fn delete<C>(id: i32, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let _ = Role::delete_by_id(id).exec(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = Role::delete_by_id(id).exec(&db).await?;
            }
        }
        Ok(())
    }

    /// Capture every complete role row, preserving the original lack of ordering.
    pub async fn list(
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<read::RoleSnapshot, read::ReadError> {
        read::RoleSnapshot::list(get_db_connection().await?, receiving).await
    }
    /// Capture a page with the original inclusive time filters and ordering.
    pub async fn page(
        params: RolePageParams,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<read::RoleSnapshot, read::ReadError> {
        read::RoleSnapshot::page(get_db_connection().await?, params, receiving).await
    }
    /// Capture one optional complete role row.
    pub async fn detail(
        id: i32,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<Option<read::RoleSnapshot>, read::ReadError> {
        read::RoleSnapshot::detail(get_db_connection().await?, id, receiving).await
    }
    /// Capture every enabled canonical assignment; empty is still a present list.
    pub async fn assigned(
        user_id: i32,
        receiving: &ng_gateway_runtime::allocation::Shared<
            ng_gateway_runtime::admission::DataLease,
        >,
    ) -> Result<read::RoleSnapshot, read::ReadError> {
        read::RoleSnapshot::assigned(get_db_connection().await?, user_id, receiving).await
    }

    pub async fn find_by_id(id: i32) -> StorageResult<Option<RoleModel>> {
        let db = get_db_connection().await?;
        Ok(Role::find_by_id(id).one(&db).await?)
    }

    pub async fn find_by_id_with_users(
        id: i32,
    ) -> StorageResult<Option<(RoleModel, Vec<UserModel>)>> {
        let db = get_db_connection().await?;
        Ok(Role::find_by_id(id)
            .find_with_related(User)
            .all(&db)
            .await?
            .pop())
    }

    pub async fn count_by_tenant_id() -> StorageResult<u64> {
        let db = get_db_connection().await?;
        Ok(Role::find().count(&db).await?)
    }

    pub async fn exists_by_code(code: &str) -> StorageResult<bool> {
        let db = get_db_connection().await?;

        Ok(Role::find()
            .filter(RoleColumn::Code.eq(code))
            .count(&db)
            .await?
            > 0)
    }

    pub async fn exists_by_id(id: i32) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        Ok(Role::find_by_id(id).count(&db).await? > 0)
    }

    pub async fn exists_by_code_exclude_id(id: i32, code: &str) -> StorageResult<bool> {
        let db = get_db_connection().await?;

        Ok(Role::find()
            .filter(RoleColumn::Id.ne(id))
            .filter(RoleColumn::Code.eq(code))
            .count(&db)
            .await?
            > 0)
    }
}
