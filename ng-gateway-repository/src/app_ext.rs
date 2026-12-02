//! Atomic extension writes and bounded SQLite snapshots owned by the host actor.
use crate::persistence::app_ext::{ActiveModel, Column, Entity};
use sea_orm::{
    sea_query::{Expr, OnConflict},
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QuerySelect, QueryTrait, Set, TransactionTrait,
};
use serde_json::Value;
use std::collections::HashMap;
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
}

impl AppExtensionStore {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Atomically insert or replace the exact app/key without loading its previous value.
    pub async fn upsert(&self, app_id: i32, key: String, value: Value) -> Result<(), DbErr> {
        Entity::insert(ActiveModel {
            app_id: Set(app_id),
            key: Set(key),
            value: Set(value),
            ..Default::default()
        })
        .on_conflict(
            OnConflict::columns([Column::AppId, Column::Key])
                .update_column(Column::Value)
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await?;
        Ok(())
    }

    /// Delete the exact key and return the confirmed affected-row count.
    pub async fn delete(&self, app_id: i32, key: &str) -> Result<bool, DbErr> {
        Ok(Entity::delete_many()
            .filter(Column::AppId.eq(app_id))
            .filter(Column::Key.eq(key))
            .exec(&self.db)
            .await?
            .rows_affected
            > 0)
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

    /// Clear only this app's entries in the installed pool.
    pub async fn clear(&self, app_id: i32) -> Result<u64, DbErr> {
        clear_app(&self.db, app_id).await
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
