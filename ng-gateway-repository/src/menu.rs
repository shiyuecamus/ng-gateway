pub mod read;

use crate::get_db_connection;
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    entities::menu::{
        ActiveModel as MenuActiveModel, Column as MenuColumn, Entity as Menu, Model as MenuModel,
    },
    enums::common::Status,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryOrder};

pub struct MenuRepository;

impl MenuRepository {
    pub async fn create<C>(menu: MenuActiveModel, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let _ = menu.insert(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = menu.insert(&db).await?;
            }
        }
        Ok(())
    }

    pub async fn update<C>(menu: MenuActiveModel, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let _ = menu.update(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = menu.update(&db).await?;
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
                let _ = Menu::delete_by_id(id).exec(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = Menu::delete_by_id(id).exec(&db).await?;
            }
        }
        Ok(())
    }

    pub async fn find_all() -> StorageResult<Vec<MenuModel>> {
        let db = get_db_connection().await?;
        Ok(Menu::find().order_by_asc(MenuColumn::Sort).all(&db).await?)
    }

    /// Capture the original status-selected menu projection in sort order.
    pub async fn with_status(
        status: Status,
        receiving: &Shared<DataLease>,
    ) -> Result<read::MenuSnapshot, read::ReadError> {
        read::MenuSnapshot::with_status(get_db_connection().await?, status, receiving).await
    }

    /// Capture the original assigned-menu IN query without adding ordering or role filters.
    pub async fn assigned(
        roles: &[i32],
        status: Status,
        receiving: &Shared<DataLease>,
    ) -> Result<read::MenuSnapshot, read::ReadError> {
        read::MenuSnapshot::assigned(get_db_connection().await?, roles, status, receiving).await
    }

    pub async fn find_by_id(id: i32) -> StorageResult<Option<MenuModel>> {
        let db = get_db_connection().await?;
        Ok(Menu::find_by_id(id).one(&db).await?)
    }

    pub async fn exists_by_id(id: i32) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        Ok(Menu::find_by_id(id).count(&db).await? > 0)
    }
}
