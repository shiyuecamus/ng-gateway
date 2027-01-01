//! Resolve commit ambiguity before allowing any later transaction to replace its witness.

use super::WriteCommit;
use ng_gateway_domain::error::storage::{TransactionRollbackFailure, WriterError};
use ng_gateway_storage::writer_identity;
use sea_orm::{
    sqlx::{self, Connection},
    ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement,
};
use std::{error::Error as StdError, sync::Arc};
use uuid::Uuid;

impl WriteCommit {
    /// Finalize a fully prepared use case. On rejection, preserve both the
    /// domain failure and the actual SQLite rollback failure if retirement fails.
    pub(crate) async fn conclude<T, E>(
        self,
        transaction: DatabaseTransaction,
        result: Result<T, E>,
    ) -> Result<T, E>
    where
        E: StdError + Send + Sync + 'static + From<WriterError>,
    {
        match result {
            Ok(value) => self.finish(transaction, || Ok(value)).await,
            Err(primary) => Err(self.abort(transaction, primary).await?),
        }
    }

    /// Identify the transaction independently of the concrete use case.
    pub(crate) fn receipt_id(&self) -> Uuid {
        self.receipt
    }

    /// Keep both causes when SQLite has already ended the transaction. Only
    /// proof of retirement and an independent absent receipt permits successors.
    pub(crate) async fn abort<E>(
        self,
        transaction: DatabaseTransaction,
        primary: E,
    ) -> Result<E, WriterError>
    where
        E: StdError + Send + Sync + 'static,
    {
        let original = transaction
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                writer_identity::SELECT,
            ))
            .await
            .ok()
            .flatten()
            .and_then(|row| row.try_get_by_index::<Option<String>>(0).ok().flatten());
        match transaction.rollback().await {
            Ok(()) => Ok(primary),
            Err(rollback) => {
                let failure = Arc::new(TransactionRollbackFailure {
                    primary: Arc::new(primary),
                    rollback: Arc::new(rollback),
                });
                if self.retire_and_observe(original).await == (true, Some(false)) {
                    return Err(WriterError::TransactionRollback {
                        operation_id: self.receipt,
                        failure,
                    });
                }
                self.fence();
                Err(WriterError::RollbackUnconfirmed {
                    operation_id: self.receipt,
                    failure,
                })
            }
        }
    }

    /// Record the transaction witness, then make the last synchronous
    /// authorization decision before submitting COMMIT. A revoked owner
    /// rolls back the witness and all business writes together.
    pub(crate) async fn finish<T, E>(
        self,
        transaction: DatabaseTransaction,
        before_commit: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: StdError + Send + Sync + 'static + From<WriterError>,
    {
        let stamp = transaction.query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE gateway_writer_witness SET receipt=? WHERE singleton=1 RETURNING (SELECT CASE WHEN count(*)=1 THEN min(name) END FROM temp.sqlite_schema WHERE type='view' AND name GLOB 'ng_gateway_writer_connection_*')",
            [self.receipt.as_bytes().as_slice().into()],
        )).await.and_then(|row| row.ok_or_else(|| DbErr::Custom("SQLite writer witness is missing".into()))?.try_get_by_index::<Option<String>>(0));
        let original = match stamp {
            Ok(id) => id,
            Err(cause) => {
                let operation_id = self.receipt_id();
                let cause = self.abort(transaction, cause).await?;
                return Err(WriterError::RolledBack {
                    operation_id,
                    cause: Arc::new(cause),
                }
                .into());
            }
        };
        let value = match before_commit() {
            Ok(value) => value,
            Err(primary) => return Err(self.abort(transaction, primary).await?),
        };
        if let Err(cause) = transaction.commit().await {
            self.resolve(original, cause).await?;
        }
        Ok(value)
    }

    pub(super) async fn resolve(
        &self,
        original: Option<String>,
        cause: DbErr,
    ) -> Result<(), WriterError> {
        let (isolated, prior) = self.retire_and_observe(original).await;
        match prior {
            Some(true) => {
                if let Some(dispatch) = self.dispatch.upgrade().filter(|_| !isolated) {
                    dispatch.fail();
                }
                Ok(())
            }
            Some(false) if isolated => Err(WriterError::RolledBack {
                operation_id: self.receipt,
                cause: Arc::new(cause),
            }),
            _ => {
                self.fence();
                Err(WriterError::CommitUnknown {
                    operation_id: self.receipt,
                    cause: Arc::new(cause),
                })
            }
        }
    }

    async fn retire_and_observe(&self, original: Option<String>) -> (bool, Option<bool>) {
        // No later job can execute until this future returns. Establish that
        // the failed checkout cannot commit before accepting negative evidence.
        let pool = self.writer.get_sqlite_connection_pool();
        let isolated = match pool.acquire().await {
            Ok(mut connection) => {
                let identity = sqlx::query_scalar::<_, Option<String>>(writer_identity::SELECT)
                    .fetch_one(&mut *connection)
                    .await
                    .ok()
                    .flatten();
                match (original.as_ref(), identity.as_ref()) {
                    (Some(original), Some(identity)) if original == identity => {
                        connection.close().await.is_ok()
                    }
                    (Some(_), Some(_)) => {
                        // SQLx may already have removed a checkout after SQLite
                        // auto-rolled back. A distinct checkout must prove it
                        // can take SQLite's sole write lock before we read the witness.
                        let acquired = match connection.begin_with("BEGIN IMMEDIATE").await {
                            Ok(fence) => fence.rollback().await.is_ok(),
                            Err(_) => false,
                        };
                        if !acquired {
                            let _closed = connection.close().await;
                        }
                        acquired
                    }
                    _ => {
                        let _closed = connection.close().await;
                        false
                    }
                }
            }
            Err(_) => false,
        };
        let observed = self
            .reader
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT receipt IS ? FROM gateway_writer_witness WHERE singleton=1",
                [self.receipt.as_bytes().as_slice().into()],
            ))
            .await;
        let prior = match observed {
            Ok(Some(row)) => row.try_get_by_index::<bool>(0).ok(),
            _ => None,
        };
        (isolated, prior)
    }

    fn fence(&self) {
        if let Some(dispatch) = self.dispatch.upgrade() {
            dispatch.fail();
        }
    }
}
