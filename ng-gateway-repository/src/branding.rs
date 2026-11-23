//! Selected branding data retains its database row until its final borrowed consumer.

use futures_util::StreamExt;
use ng_gateway_error::{storage::StorageError, StorageResult};
use ng_gateway_models::entities::branding::{Column as BrandingColumn, Entity as Branding};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Row, Sqlite},
    ConnAcquireErr, ConnectionTrait, DatabaseConnection, DatabaseConnectionType, DbErr,
    EntityTrait, QueryResult, QuerySelect, QueryTrait, RuntimeErr,
};

/// Fixed primary key used for the system branding singleton row.
pub const BRANDING_SINGLETON_ID: i32 = 1;

/// One requested asset, selected without loading the other asset.
#[derive(Debug, Clone, Copy)]
pub enum BrandingAssetKind {
    Logo,
    Favicon,
}

impl BrandingAssetKind {
    fn columns(self) -> (BrandingColumn, BrandingColumn) {
        match self {
            Self::Logo => (BrandingColumn::LogoMime, BrandingColumn::LogoBytes),
            Self::Favicon => (BrandingColumn::FaviconMime, BrandingColumn::FaviconBytes),
        }
    }
}

/// The selected metadata row owns the native data behind the borrowed title.
#[derive(Debug)]
pub struct BrandingMetadata {
    row: QueryResult,
}

impl BrandingMetadata {
    /// Borrow the title while its native row and original storage lease remain live.
    pub fn title(&self) -> StorageResult<&str> {
        sqlite_row(&self.row)?
            .try_get("app_title")
            .map_err(decode_error)
    }

    /// Preserve the database trigger's original optional cache timestamp.
    pub fn updated_at(&self) -> StorageResult<Option<DateTimeUtc>> {
        self.row
            .try_get("", "updated_at")
            .map_err(StorageError::from)
    }
}

/// One query snapshot retains MIME, bytes and timestamp under the original row owner.
#[derive(Debug)]
pub struct BrandingAsset {
    row: QueryResult,
}

impl BrandingAsset {
    /// Borrow MIME without creating an independently allocated database result copy.
    pub fn mime(&self) -> StorageResult<&str> {
        sqlite_row(&self.row)?.try_get("mime").map_err(decode_error)
    }

    /// Borrow BLOB data; the receiving output owner must admit any actual copy.
    pub fn bytes(&self) -> StorageResult<&[u8]> {
        sqlite_row(&self.row)?
            .try_get("bytes")
            .map_err(decode_error)
    }

    /// Read the timestamp from the same snapshot as the borrowed BLOB.
    pub fn updated_at(&self) -> StorageResult<Option<DateTimeUtc>> {
        self.row
            .try_get("", "updated_at")
            .map_err(StorageError::from)
    }
}

fn sqlite_row(row: &QueryResult) -> StorageResult<&sqlx::sqlite::SqliteRow> {
    row.try_as_sqlite_row().ok_or_else(|| {
        DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "borrowed branding result",
        }
        .into()
    })
}

fn decode_error(error: sqlx::Error) -> StorageError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

/// Preserve the existing SeaORM mutation error category at the owned SQLx boundary.
fn execution_error(error: sqlx::Error) -> StorageError {
    DbErr::Exec(RuntimeErr::SqlxError(error.into())).into()
}

/// Persist the branding singleton without decoding unrelated binary assets.
pub struct BrandingRepository;

impl BrandingRepository {
    /// Select public metadata without selecting either image BLOB.
    pub async fn metadata<C: ConnectionTrait>(db: &C) -> StorageResult<Option<BrandingMetadata>> {
        let query = Branding::find_by_id(BRANDING_SINGLETON_ID)
            .select_only()
            .column(BrandingColumn::AppTitle)
            .column(BrandingColumn::UpdatedAt)
            .into_query();
        Ok(db
            .query_one(&query)
            .await?
            .map(|row| BrandingMetadata { row }))
    }

    /// Select exactly one asset while retaining a consistent timestamp and body snapshot.
    pub async fn asset<C: ConnectionTrait>(
        db: &C,
        kind: BrandingAssetKind,
    ) -> StorageResult<Option<BrandingAsset>> {
        let (mime, bytes) = kind.columns();
        let query = Branding::find_by_id(BRANDING_SINGLETON_ID)
            .select_only()
            .column_as(mime, "mime")
            .column_as(bytes, "bytes")
            .column(BrandingColumn::UpdatedAt)
            .into_query();
        Ok(db.query_one(&query).await?.map(|row| BrandingAsset { row }))
    }

    /// Update the title with its original data receipt retained by native parameters.
    pub async fn update_title(
        db: &DatabaseConnection,
        title: String,
        owner: &Shared<DataLease>,
    ) -> StorageResult<()> {
        let mut arguments = Self::parameters(owner)?;
        arguments
            .add(title)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        arguments
            .add(BRANDING_SINGLETON_ID)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        Self::execute_update(db, "UPDATE branding SET app_title=? WHERE id=?", arguments).await
    }

    /// Atomically replace logo fields without copying their admitted payload backing.
    pub async fn update_logo(
        db: &DatabaseConnection,
        mime: String,
        bytes: Vec<u8>,
        owner: &Shared<DataLease>,
    ) -> StorageResult<()> {
        let mut arguments = Self::parameters(owner)?;
        arguments
            .add(mime)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        arguments
            .add(bytes)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        arguments
            .add(BRANDING_SINGLETON_ID)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        Self::execute_update(
            db,
            "UPDATE branding SET logo_mime=?,logo_bytes=? WHERE id=?",
            arguments,
        )
        .await
    }

    /// Atomically replace favicon fields while the original parameter owner survives cancellation.
    pub async fn update_favicon(
        db: &DatabaseConnection,
        mime: String,
        bytes: Vec<u8>,
        owner: &Shared<DataLease>,
    ) -> StorageResult<()> {
        let mut arguments = Self::parameters(owner)?;
        arguments
            .add(mime)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        arguments
            .add(bytes)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        arguments
            .add(BRANDING_SINGLETON_ID)
            .map_err(sqlx::Error::Encode)
            .map_err(execution_error)?;
        Self::execute_update(
            db,
            "UPDATE branding SET favicon_mime=?,favicon_bytes=? WHERE id=?",
            arguments,
        )
        .await
    }

    fn parameters(owner: &Shared<DataLease>) -> StorageResult<SqliteArguments> {
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(owner)
            .map_err(sqlx::Error::Io)
            .map_err(execution_error)?;
        arguments.reserve(3, 0);
        Ok(arguments)
    }

    /// Drain real results without discarding the first error or guessing from early EOF.
    async fn execute_update(
        db: &DatabaseConnection,
        statement: &'static str,
        arguments: SqliteArguments,
    ) -> StorageResult<()> {
        if !matches!(
            db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(match &db.inner {
                DatabaseConnectionType::Disconnected => {
                    DbErr::Conn(RuntimeErr::Internal("Disconnected".into())).into()
                }
                _ => DbErr::BackendNotSupported {
                    db: "non-SQLx-SQLite",
                    ctx: "owned branding parameters",
                }
                .into(),
            });
        }
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(|error| match error {
                sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
                sqlx::Error::PoolClosed => {
                    DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)
                }
                error => DbErr::Conn(RuntimeErr::SqlxError(error.into())),
            })?;
        let mut first_error = None;
        let mut count = 0_usize;
        let mut affected = 0;
        let mut unexpected_row = false;
        {
            let mut results =
                (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(statement, arguments));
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
            return Err(execution_error(error));
        }
        if count != 1 || unexpected_row {
            // A cancelled native transport may close before publishing a result.
            // Keep its connection out of the pool and collect actual native shutdown.
            connection.close().await.map_err(execution_error)?;
            return Err(execution_error(sqlx::Error::Protocol(
                "branding update did not produce exactly one completion".into(),
            )));
        }
        match affected {
            1 => Ok(()),
            0 => Err(StorageError::EntityNotFound("branding".into())),
            affected => Err(StorageError::UnexpectedMutationCount {
                entity: "branding",
                expected: 1,
                affected,
            }),
        }
    }
}
