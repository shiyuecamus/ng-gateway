//! Selected branding data retains its database row until its final borrowed consumer.

use crate::{
    persistence::branding::{Column, Entity},
    writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use futures_util::StreamExt;
use ng_gateway_domain::{
    error::{storage::StorageError, StorageResult},
    ports::branding::{
        BrandingAssetKind, BrandingAssetView, BrandingMetadataView, BrandingReader, BrandingWriter,
    },
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Row, Sqlite},
    ConnectionTrait, DatabaseConnection, DatabaseConnectionType, DbErr, EntityTrait, QueryResult,
    QuerySelect, QueryTrait, RuntimeErr, TransactionTrait,
};
use sqlx::{sqlite::SqliteRow, Error as SqlxError};
use std::sync::Arc;

/// Fixed primary key used for the system branding singleton row.
const BRANDING_SINGLETON_ID: i32 = 1;

/// The selected metadata row owns the native data behind the borrowed title.
#[derive(Debug)]
struct BrandingMetadata {
    row: QueryResult,
}

impl BrandingMetadata {
    /// Borrow the title while its native row and original storage lease remain live.
    fn title(&self) -> StorageResult<&str> {
        sqlite_row(&self.row)?
            .try_get("app_title")
            .map_err(decode_error)
    }

    /// Preserve the database trigger's original optional cache timestamp.
    fn updated_at(&self) -> StorageResult<Option<DateTimeUtc>> {
        self.row
            .try_get("", "updated_at")
            .map_err(StorageError::database)
    }

    /// Borrow the metadata fields in their original decoding order.
    fn view(&self) -> StorageResult<BrandingMetadataView<'_>> {
        Ok(BrandingMetadataView {
            title: self.title()?,
            updated_at: self.updated_at()?,
        })
    }
}

/// One query snapshot retains MIME, bytes and timestamp under the original row owner.
#[derive(Debug)]
struct BrandingAsset {
    row: QueryResult,
}

impl BrandingAsset {
    /// Borrow MIME without creating an independently allocated database result copy.
    fn mime(&self) -> StorageResult<&str> {
        sqlite_row(&self.row)?.try_get("mime").map_err(decode_error)
    }

    /// Borrow BLOB data; the receiving output owner must admit any actual copy.
    fn bytes(&self) -> StorageResult<&[u8]> {
        sqlite_row(&self.row)?
            .try_get("bytes")
            .map_err(decode_error)
    }

    /// Read the timestamp from the same snapshot as the borrowed BLOB.
    fn updated_at(&self) -> StorageResult<Option<DateTimeUtc>> {
        self.row
            .try_get("", "updated_at")
            .map_err(StorageError::database)
    }

    /// Borrow the asset fields while their original row and byte owner remain live.
    fn view(&self) -> StorageResult<BrandingAssetView<'_>> {
        Ok(BrandingAssetView {
            bytes: self.bytes()?,
            mime: self.mime()?,
            updated_at: self.updated_at()?,
        })
    }
}

fn sqlite_row(row: &QueryResult) -> StorageResult<&SqliteRow> {
    row.try_as_sqlite_row().ok_or_else(|| {
        StorageError::database(DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "borrowed branding result",
        })
    })
}

fn decode_error(error: SqlxError) -> StorageError {
    StorageError::database(DbErr::Query(RuntimeErr::SqlxError(error.into())))
}

/// Preserve the existing SeaORM mutation error category at the owned SQLx boundary.
fn execution_error(error: SqlxError) -> StorageError {
    StorageError::database(DbErr::Exec(RuntimeErr::SqlxError(error.into())))
}

/// Branding reads and writes share the pool retained by the installed repository.
pub(crate) struct SqliteBranding {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

#[async_trait(?Send)]
impl BrandingReader for SqliteBranding {
    async fn metadata(
        &self,
        receive: &mut dyn for<'a> FnMut(BrandingMetadataView<'a>),
    ) -> StorageResult<()> {
        if let Some(metadata) = self.select_metadata().await? {
            receive(metadata.view()?);
        }
        Ok(())
    }

    async fn asset(
        &self,
        kind: BrandingAssetKind,
        receive: &mut dyn for<'a> FnMut(BrandingAssetView<'a>),
    ) -> StorageResult<()> {
        if let Some(asset) = self.select_asset(kind).await? {
            receive(asset.view()?);
        }
        Ok(())
    }
}

#[async_trait]
impl BrandingWriter for SqliteBranding {
    async fn update_title(&self, title: String, owner: &Shared<DataLease>) -> StorageResult<()> {
        self.write(BrandingChange::Title(title), owner).await
    }
    async fn update_logo(
        &self,
        mime: String,
        bytes: Vec<u8>,
        owner: &Shared<DataLease>,
    ) -> StorageResult<()> {
        self.write(
            BrandingChange::Asset(BrandingAssetKind::Logo, mime, bytes),
            owner,
        )
        .await
    }
    async fn update_favicon(
        &self,
        mime: String,
        bytes: Vec<u8>,
        owner: &Shared<DataLease>,
    ) -> StorageResult<()> {
        self.write(
            BrandingChange::Asset(BrandingAssetKind::Favicon, mime, bytes),
            owner,
        )
        .await
    }
}

impl SqliteBranding {
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
    }

    /// Select public metadata without selecting either image BLOB.
    async fn select_metadata(&self) -> StorageResult<Option<BrandingMetadata>> {
        let query = Entity::find_by_id(BRANDING_SINGLETON_ID)
            .select_only()
            .column(Column::AppTitle)
            .column(Column::UpdatedAt)
            .into_query();
        Ok(self
            .db
            .query_one(&query)
            .await
            .map_err(StorageError::database)?
            .map(|row| BrandingMetadata { row }))
    }

    /// Select exactly one asset while retaining a consistent timestamp and body snapshot.
    async fn select_asset(&self, kind: BrandingAssetKind) -> StorageResult<Option<BrandingAsset>> {
        let (mime, bytes) = match kind {
            BrandingAssetKind::Logo => (Column::LogoMime, Column::LogoBytes),
            BrandingAssetKind::Favicon => (Column::FaviconMime, Column::FaviconBytes),
        };
        let query = Entity::find_by_id(BRANDING_SINGLETON_ID)
            .select_only()
            .column_as(mime, "mime")
            .column_as(bytes, "bytes")
            .column(Column::UpdatedAt)
            .into_query();
        Ok(self
            .db
            .query_one(&query)
            .await
            .map_err(StorageError::database)?
            .map(|row| BrandingAsset { row }))
    }

    fn parameters(owner: &Shared<DataLease>) -> StorageResult<SqliteArguments> {
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(owner)
            .map_err(SqlxError::Io)
            .map_err(execution_error)?;
        arguments.reserve(3, 0);
        Ok(arguments)
    }

    async fn write(
        &self,
        change: BrandingChange,
        receiving: &Shared<DataLease>,
    ) -> StorageResult<()> {
        let bytes = match &change {
            BrandingChange::Title(title) => title.capacity(),
            BrandingChange::Asset(_, mime, bytes) => {
                mime.capacity().saturating_add(bytes.capacity())
            }
        };
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes,
                    work: 1,
                    deadline: None,
                },
                || {
                    Ok(WriteBranding {
                        change,
                        receiving: receiving.clone(),
                    })
                },
            )
            .await
    }
}

#[cfg(test)]
#[path = "../../tests/unit/branding.rs"]
mod tests;

enum BrandingChange {
    Title(String),
    Asset(BrandingAssetKind, String, Vec<u8>),
}
struct WriteBranding {
    change: BrandingChange,
    receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for WriteBranding {
    type Output = ();
    type Error = StorageError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> StorageResult<()> {
        if matches!(db.inner, DatabaseConnectionType::Disconnected) {
            return Err(StorageError::database(DbErr::Conn(RuntimeErr::Internal(
                "Disconnected".into(),
            ))));
        }
        let mut arguments = SqliteBranding::parameters(&self.receiving)?;
        let statement = match self.change {
            BrandingChange::Title(title) => {
                arguments
                    .add(title)
                    .map_err(SqlxError::Encode)
                    .map_err(execution_error)?;
                "UPDATE branding SET app_title=? WHERE id=?"
            }
            BrandingChange::Asset(kind, mime, bytes) => {
                arguments
                    .add(mime)
                    .map_err(SqlxError::Encode)
                    .map_err(execution_error)?;
                arguments
                    .add(bytes)
                    .map_err(SqlxError::Encode)
                    .map_err(execution_error)?;
                match kind {
                    BrandingAssetKind::Logo => {
                        "UPDATE branding SET logo_mime=?,logo_bytes=? WHERE id=?"
                    }
                    BrandingAssetKind::Favicon => {
                        "UPDATE branding SET favicon_mime=?,favicon_bytes=? WHERE id=?"
                    }
                }
            }
        };
        arguments
            .add(BRANDING_SINGLETON_ID)
            .map_err(SqlxError::Encode)
            .map_err(execution_error)?;
        let tx = db.begin().await.map_err(StorageError::database)?;
        let result = tx
            .with_sqlite_connection(move |connection| {
                Box::pin(async move {
                    let mut first_error = None;
                    let mut count = 0_usize;
                    let mut affected = 0;
                    let mut unexpected_row = false;
                    {
                        let mut results =
                            (&mut *connection)
                                .fetch_many(sqlx::query_with::<Sqlite, _>(statement, arguments));
                        while let Some(result) = results.next().await {
                            match result {
                                Ok(Either::Left(done)) => {
                                    count = count.saturating_add(1);
                                    if count == 1 {
                                        affected = done.rows_affected();
                                    }
                                }
                                Ok(Either::Right(_row)) => unexpected_row = true,
                                Err(error) => {
                                    if first_error.is_none() {
                                        first_error = Some(error);
                                    }
                                }
                            }
                        }
                    }

                    if let Some(error) = first_error {
                        return Err(DbErr::Exec(RuntimeErr::SqlxError(error.into())));
                    }
                    if count != 1 || unexpected_row {
                        return Err(DbErr::Exec(RuntimeErr::SqlxError(
                            SqlxError::Protocol(
                                "branding update did not produce exactly one completion".into(),
                            )
                            .into(),
                        )));
                    }
                    Ok(affected)
                })
            })
            .await
            .map_err(StorageError::database)
            .and_then(|affected| match affected {
                1 => Ok(()),
                0 => Err(StorageError::EntityNotFound("branding".into())),
                affected => Err(StorageError::UnexpectedMutationCount {
                    entity: "branding",
                    expected: 1,
                    affected,
                }),
            });
        commit.conclude(tx, result).await
    }
}
