pub mod read;

use crate::get_db_connection;
use ng_gateway_error::StorageResult;
use ng_gateway_models::{
    domain::user::UserPageParams,
    entities::{
        role::{Entity as Role, Model as RoleModel},
        user::{
            ActiveModel as UserActiveModel, Column as UserColumn, Entity as User,
            Model as UserModel,
        },
    },
    enums::common::Status,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, PaginatorTrait,
    QueryFilter,
};

pub struct UserRepository;

impl UserRepository {
    pub async fn create<C>(user: UserActiveModel, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let _ = user.insert(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = user.insert(&db).await?;
            }
        }
        Ok(())
    }

    pub async fn update<C>(user: UserActiveModel, db: Option<&C>) -> StorageResult<()>
    where
        C: ConnectionTrait,
    {
        match db {
            Some(conn) => {
                let _ = user.update(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = user.update(&db).await?;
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
                let _ = User::delete_by_id(id).exec(conn).await?;
            }
            None => {
                let db = get_db_connection().await?;
                let _ = User::delete_by_id(id).exec(&db).await?;
            }
        }
        Ok(())
    }

    /// Capture the original unordered public-user projection under its receiving owner.
    pub async fn list(
        receiving: &Shared<DataLease>,
    ) -> Result<read::UserSnapshot, read::ReadError> {
        read::UserSnapshot::list(get_db_connection().await?, receiving).await
    }

    pub async fn find_by_id_with_roles(
        id: i32,
    ) -> StorageResult<Option<(UserModel, Vec<RoleModel>)>> {
        let db = get_db_connection().await?;

        Ok(User::find()
            .find_with_related(Role)
            .filter(UserColumn::Id.eq(id))
            .all(&db)
            .await?
            .pop())
    }

    /// Count and capture the original filtered page without returning unowned DTO data.
    pub async fn page(
        params: UserPageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<read::UserSnapshot, read::ReadError> {
        read::UserSnapshot::page(get_db_connection().await?, params, receiving).await
    }

    /// Capture an optional user projection; absence is separate from later decode failures.
    pub async fn detail(
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<read::UserSnapshot>, read::ReadError> {
        read::UserSnapshot::detail(get_db_connection().await?, id, receiving).await
    }

    pub async fn find_by_id(id: i32) -> StorageResult<Option<UserModel>> {
        let db = get_db_connection().await?;
        Ok(User::find_by_id(id).one(&db).await?)
    }

    pub async fn find_by_username(username: &str) -> StorageResult<Option<UserModel>> {
        let db = get_db_connection().await?;
        Ok(User::find()
            .filter(UserColumn::Username.eq(username))
            .one(&db)
            .await?)
    }

    pub async fn find_by_username_and_status(
        username: &str,
        status: Status,
    ) -> StorageResult<Option<UserModel>> {
        let db = get_db_connection().await?;
        Ok(User::find()
            .filter(UserColumn::Username.eq(username))
            .filter(UserColumn::Status.eq(status))
            .one(&db)
            .await?)
    }

    pub async fn count_by_tenant_id() -> StorageResult<u64> {
        let db = get_db_connection().await?;
        Ok(User::find().count(&db).await?)
    }

    pub async fn exists_by_username_email_phone(
        username: Option<&str>,
        email: Option<&str>,
        phone: Option<&str>,
    ) -> StorageResult<bool> {
        let db = get_db_connection().await?;

        if let Some(condition) = Self::build_username_email_phone_condition(username, email, phone)
        {
            Ok(User::find().filter(condition).count(&db).await? > 0)
        } else {
            Ok(false)
        }
    }

    pub async fn exists_by_id(id: i32) -> StorageResult<bool> {
        let db = get_db_connection().await?;
        Ok(User::find_by_id(id).count(&db).await? > 0)
    }

    pub async fn exists_by_username_email_phone_exclude_id(
        id: i32,
        username: Option<&str>,
        email: Option<&str>,
        phone: Option<&str>,
    ) -> StorageResult<bool> {
        let db = get_db_connection().await?;

        if let Some(condition) = Self::build_username_email_phone_condition(username, email, phone)
        {
            Ok(User::find()
                .filter(UserColumn::Id.ne(id))
                .filter(condition)
                .count(&db)
                .await?
                > 0)
        } else {
            Ok(false)
        }
    }

    fn build_username_email_phone_condition(
        username: Option<&str>,
        email: Option<&str>,
        phone: Option<&str>,
    ) -> Option<Condition> {
        let mut conditions = vec![];

        if let Some(username) = username {
            conditions.push(UserColumn::Username.eq(username));
        }

        if let Some(email) = email {
            conditions.push(UserColumn::Email.eq(email));
        }

        if let Some(phone) = phone {
            conditions.push(UserColumn::Phone.eq(phone));
        }

        if conditions.is_empty() {
            None
        } else {
            Some(
                conditions
                    .into_iter()
                    .fold(Condition::any(), |acc, condition| acc.add(condition)),
            )
        }
    }
}
