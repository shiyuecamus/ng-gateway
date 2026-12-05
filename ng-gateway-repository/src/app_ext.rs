//! Atomic extension writes and bounded SQLite snapshots owned by the host actor.
use crate::{
    persistence::app_ext::{ActiveModel, Column, Entity},
    writer::{input, SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::error::{
    storage::{StorageError, WriterError},
    StorageResult,
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{
    sea_query::{Expr, OnConflict},
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QuerySelect, QueryTrait, Set, TransactionTrait,
};
use serde_json::Value;
use std::{collections::HashMap, mem::size_of, sync::Arc, time::Instant};
use thiserror::Error;

/// A storage limit is distinct from a failed database operation.
#[derive(Debug, Error)]
pub enum ExtensionStoreError {
    /// No partial snapshot is returned when rows or bytes exceed the request budget.
    #[error("extension snapshot exceeds its row or byte budget")]
    Capacity,
    /// The database did not confirm the operation.
    #[error("extension database operation failed: {0}")]
    Database(#[from] DbErr),
}

/// App-scoped extension data on the original installed SQLite pool.
#[derive(Clone)]
pub struct AppExtensionStore {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

impl AppExtensionStore {
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
    }

    /// Atomically insert or replace the app/key if this command starts before the original deadline.
    pub async fn upsert(
        &self,
        app_id: i32,
        key: String,
        mut value: Value,
        deadline: Instant,
    ) -> StorageResult<()> {
        let mut admission = WriteAdmission {
            class: WriteClass::Application,
            bytes: key.capacity(),
            work: 1,
            deadline: Some(deadline),
        };
        admission.charge_json(&value, self.writer.application_work_limit())?;
        self.writer
            .submit(admission, || {
                let credit = self.writer.retain_input(admission.bytes)?;
                input::compact_numbers(&mut value);
                Ok(ExtensionChange {
                    app_id,
                    mutation: Mutation::Upsert(key, value),
                    _credit: credit,
                })
            })
            .await
            .map(|_| ())
    }

    /// Delete the exact key and return its confirmed outcome after deadline-bound queue admission.
    pub async fn delete(&self, app_id: i32, key: String, deadline: Instant) -> StorageResult<bool> {
        let admission = WriteAdmission {
            class: WriteClass::Application,
            bytes: key.capacity(),
            work: 1,
            deadline: Some(deadline),
        };
        self.writer
            .submit(admission, || {
                Ok(ExtensionChange {
                    app_id,
                    mutation: Mutation::Delete(key),
                    _credit: self.writer.retain_input(admission.bytes)?,
                })
            })
            .await
            .map(|count| count != 0)
    }

    /// Delete exactly these keys in one confirmed app-scoped SQLite transaction.
    pub async fn delete_many(
        &self,
        app_id: i32,
        keys: Vec<String>,
        deadline: Instant,
    ) -> StorageResult<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        let mut admission = WriteAdmission {
            class: WriteClass::Application,
            bytes: keys
                .capacity()
                .checked_mul(size_of::<String>())
                .ok_or(WriterError::TooLarge)?,
            work: keys.len(),
            deadline: Some(deadline),
        };
        for key in &keys {
            admission.charge_bytes(key.capacity())?;
        }
        self.writer
            .submit(admission, || {
                Ok(ExtensionChange {
                    app_id,
                    mutation: Mutation::DeleteMany(keys),
                    _credit: self.writer.retain_input(admission.bytes)?,
                })
            })
            .await
    }

    /// Check presence without decoding persisted JSON.
    pub async fn exists(&self, app_id: i32, key: &str) -> Result<bool, DbErr> {
        Ok(Entity::find()
            .filter(Column::AppId.eq(app_id))
            .filter(Column::Key.eq(key))
            .count(&self.db)
            .await?
            > 0)
    }

    /// Clear this app's entries when the writer can start within the original deadline.
    pub async fn clear(&self, app_id: i32, deadline: Instant) -> StorageResult<u64> {
        let maximum = self.writer.application_work_limit();
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes: 0,
                    work: maximum.max(1),
                    deadline: Some(deadline),
                },
                || {
                    Ok(ExtensionChange {
                        app_id,
                        mutation: Mutation::Clear(maximum),
                        _credit: self.writer.retain_input(0)?,
                    })
                },
            )
            .await
    }

    /// Count rows without loading keys or values.
    pub async fn count(&self, app_id: i32) -> Result<u64, DbErr> {
        Entity::find()
            .filter(Column::AppId.eq(app_id))
            .count(&self.db)
            .await
    }

    /// Read a bounded key snapshot; oversized legacy values do not prevent listing keys.
    pub async fn keys(
        &self,
        app_id: i32,
        max_keys: usize,
        max_bytes: usize,
    ) -> Result<Vec<String>, ExtensionStoreError> {
        Ok(self
            .snapshot(app_id, None, max_keys, max_bytes)
            .await?
            .into_iter()
            .map(|(key, _)| key)
            .collect())
    }

    /// Preflight byte lengths before fetching JSON, within the same read transaction.
    pub async fn get_many(
        &self,
        app_id: i32,
        keys: &[&str],
        max_keys: usize,
        max_bytes: usize,
    ) -> Result<HashMap<String, Value>, ExtensionStoreError> {
        if keys.len() > max_keys {
            return Err(ExtensionStoreError::Capacity);
        }
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .snapshot(app_id, Some(keys), max_keys, max_bytes)
            .await?
            .into_iter()
            .collect())
    }

    async fn snapshot(
        &self,
        app_id: i32,
        keys: Option<&[&str]>,
        max_keys: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Value)>, ExtensionStoreError> {
        if !(1..=1024).contains(&max_keys) || max_bytes < 32 {
            return Err(ExtensionStoreError::Capacity);
        }
        let transaction = self.db.begin().await?;
        let result = Self::read_snapshot(&transaction, app_id, keys, max_keys, max_bytes).await;
        match result {
            Ok(rows) => {
                transaction.commit().await?;
                Ok(rows)
            }
            Err(error) => {
                transaction.rollback().await?;
                Err(error)
            }
        }
    }

    async fn read_snapshot(
        db: &DatabaseTransaction,
        app_id: i32,
        keys: Option<&[&str]>,
        max_keys: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Value)>, ExtensionStoreError> {
        let mut query = Entity::find().filter(Column::AppId.eq(app_id));
        if let Some(keys) = keys {
            query = query.filter(Column::Key.is_in(keys.iter().copied()));
        }
        // octet_length(column) reads SQLite record metadata, not the potentially huge
        // payload. Six bytes per key byte cover JSON escaping; reserve structure too.
        let sizes: Vec<(i32, i64, i64)> = query
            .select_only()
            .column(Column::Id)
            .expr_as(Expr::cust("octet_length(\"key\")"), "key_bytes")
            .expr_as(
                Expr::cust(if keys.is_some() {
                    "octet_length(value)"
                } else {
                    "0"
                }),
                "value_bytes",
            )
            .limit(max_keys as u64 + 1)
            .into_tuple()
            .all(db)
            .await?;
        if sizes.len() > max_keys {
            return Err(ExtensionStoreError::Capacity);
        }
        let mut remaining = max_bytes
            .checked_sub(32)
            .ok_or(ExtensionStoreError::Capacity)?;
        for (_, key_bytes, value_bytes) in &sizes {
            let cost = usize::try_from(*key_bytes)
                .ok()
                .and_then(|n| n.checked_mul(6))
                .and_then(|n| {
                    usize::try_from(*value_bytes)
                        .ok()
                        .and_then(|value| n.checked_add(value))
                })
                .and_then(|n| n.checked_add(16))
                .ok_or(ExtensionStoreError::Capacity)?;
            remaining = remaining
                .checked_sub(cost)
                .ok_or(ExtensionStoreError::Capacity)?;
        }
        if sizes.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = Entity::find()
            .filter(Column::AppId.eq(app_id))
            .filter(Column::Id.is_in(sizes.into_iter().map(|(id, _, _)| id)))
            .select_only()
            .column(Column::Key);
        if keys.is_some() {
            query = query.column(Column::Value);
        }
        let statement = query.build(db.get_database_backend());
        db.query_all_raw(statement)
            .await?
            .into_iter()
            .map(|row| {
                Ok((
                    row.try_get("", "key")?,
                    if keys.is_some() {
                        row.try_get("", "value")?
                    } else {
                        Value::Null
                    },
                ))
            })
            .collect()
    }
}

/// Clear the app from the supplied original actor pool or deletion transaction.
pub(crate) async fn clear_app(
    connection: &impl ConnectionTrait,
    app_id: i32,
) -> Result<u64, DbErr> {
    Ok(Entity::delete_many()
        .filter(Column::AppId.eq(app_id))
        .exec(connection)
        .await?
        .rows_affected)
}

enum Mutation {
    Upsert(String, Value),
    Delete(String),
    DeleteMany(Vec<String>),
    Clear(usize),
}
struct ExtensionChange {
    app_id: i32,
    mutation: Mutation,
    _credit: ByteLease,
}

#[async_trait]
impl WriteCommand for ExtensionChange {
    type Output = u64;
    type Error = StorageError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> StorageResult<u64> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let result: StorageResult<u64> = async {
            match self.mutation {
                Mutation::Upsert(key, value) => {
                    Entity::insert(ActiveModel {
                        app_id: Set(self.app_id),
                        key: Set(key),
                        value: Set(value),
                        ..Default::default()
                    })
                    .on_conflict(
                        OnConflict::columns([Column::AppId, Column::Key])
                            .update_column(Column::Value)
                            .to_owned(),
                    )
                    .exec_without_returning(&tx)
                    .await
                    .map_err(StorageError::database)?;
                    Ok(1)
                }
                Mutation::Delete(key) => Entity::delete_many()
                    .filter(Column::AppId.eq(self.app_id))
                    .filter(Column::Key.eq(key))
                    .exec(&tx)
                    .await
                    .map(|result| result.rows_affected)
                    .map_err(StorageError::database),
                Mutation::DeleteMany(keys) => Entity::delete_many()
                    .filter(Column::AppId.eq(self.app_id))
                    .filter(Column::Key.is_in(keys))
                    .exec(&tx)
                    .await
                    .map(|result| result.rows_affected)
                    .map_err(StorageError::database),
                Mutation::Clear(maximum) => {
                    let count = Entity::find()
                        .filter(Column::AppId.eq(self.app_id))
                        .count(&tx)
                        .await
                        .map_err(StorageError::database)?;
                    if count > maximum as u64 {
                        return Err(WriterError::TooLarge.into());
                    }
                    clear_app(&tx, self.app_id)
                        .await
                        .map_err(StorageError::database)
                }
            }
        }
        .await;
        commit.conclude(tx, result).await
    }
}
