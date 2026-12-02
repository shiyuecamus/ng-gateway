mod read;

use crate::persistence::user::{Column as UserColumn, Entity as User};
use async_trait::async_trait;
use ng_gateway_domain::{
    error::{storage::StorageError, StorageResult},
    ports::user_profile::{
        UserIdentityCheck, UserProfileRead, UserProfileReadError, UserProfileReader,
        UserProfileRows,
    },
    web::input::InputRetention,
};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
};

/// Installed User profile adapter over the original SQLite pool.
pub(super) struct SqliteUserProfile {
    db: DatabaseConnection,
}

impl SqliteUserProfile {
    pub(super) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

#[async_trait(?Send)]
impl UserProfileReader for SqliteUserProfile {
    async fn identity_conflicts(&self, selection: UserIdentityCheck<'_>) -> StorageResult<bool> {
        let condition = Condition::any()
            .add_option(
                selection
                    .username
                    .map(|value| UserColumn::Username.eq(value)),
            )
            .add_option(selection.email.map(|value| UserColumn::Email.eq(value)))
            .add_option(selection.phone.map(|value| UserColumn::Phone.eq(value)));
        if condition.is_empty() {
            return Ok(false);
        }
        let query = match selection.excluded {
            Some(id) => User::find().filter(UserColumn::Id.ne(id)),
            None => User::find(),
        };
        Ok(query
            .filter(condition)
            .count(&self.db)
            .await
            .map_err(StorageError::database)?
            > 0)
    }

    async fn read(
        &self,
        selection: UserProfileRead,
        retention: &InputRetention,
        consume: &mut dyn for<'row> FnMut(Option<&'row dyn UserProfileRows>),
    ) -> Result<(), UserProfileReadError> {
        let receiving = retention.storage_credit();
        let db = self.db.clone();
        let snapshot = match selection {
            UserProfileRead::List => Some(read::UserSnapshot::list(db, receiving).await?),
            UserProfileRead::Page(query) => {
                Some(read::UserSnapshot::page(db, query, receiving).await?)
            }
            UserProfileRead::Detail(id) => read::UserSnapshot::detail(db, id, receiving).await?,
        };
        consume(snapshot.as_ref().map(|row| row as &dyn UserProfileRows));
        Ok(())
    }

    async fn exists(
        &self,
        id: i32,
        retention: &InputRetention,
    ) -> Result<bool, UserProfileReadError> {
        read::UserSnapshot::exists(self.db.clone(), id, retention.storage_credit())
            .await
            .map_err(Into::into)
    }
}
