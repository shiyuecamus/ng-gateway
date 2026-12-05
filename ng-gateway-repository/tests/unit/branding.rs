//! Real SQLite branding behavior with pre-admitted owned mutation parameters.

use super::{SqliteBranding, BRANDING_SINGLETON_ID};
use crate::writer::SqliteWriter;
use ng_gateway_domain::{
    error::storage::StorageError,
    ports::branding::{BrandingAssetKind, BrandingReader, BrandingWriter},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
};
use ng_gateway_test_support::sqlite::{database_cause, InstalledSqlite};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{sqlite::SqliteResultLimitError, Error as SqlxError},
    ConnAcquireErr, ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection,
    DbErr, FromQueryResult, RuntimeErr, Statement,
};
use std::{
    error::Error,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    time::Duration,
};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// Complete SQLite data used to check the selective public read boundary.
#[derive(Debug, FromQueryResult)]
struct BrandingSnapshot {
    app_title: String,
    logo_mime: String,
    logo_bytes: Vec<u8>,
    favicon_mime: String,
    favicon_bytes: Vec<u8>,
    created_at: Option<DateTimeUtc>,
    updated_at: Option<DateTimeUtc>,
}

impl BrandingSnapshot {
    async fn read(db: &DatabaseConnection) -> Result<Option<Self>, DbErr> {
        let row = db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT id, app_title, logo_mime, logo_bytes, favicon_mime, favicon_bytes, created_at, updated_at FROM branding WHERE id=?",
                [BRANDING_SINGLETON_ID.into()],
            ))
            .await?;
        row.as_ref()
            .map(|row| Self::from_query_result(row, ""))
            .transpose()
    }
}

fn admitted_title(original: &ByteBudget, text: &str) -> StdResult<(String, Shared<DataLease>)> {
    let credit = original
        .reserve(text.len())
        .ok_or(StdErrorKind::OutOfMemory)?;
    let owner = Shared::try_new(original, || DataLease::from(credit))?;
    let mut title = String::new();
    title
        .try_reserve_exact(text.len())
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    assert_eq!(title.capacity(), text.len());
    title.push_str(text);
    Ok((title, owner))
}

fn admitted_asset(
    original: &ByteBudget,
    mime: &str,
    source: &[u8],
) -> StdResult<(String, Vec<u8>, Shared<DataLease>)> {
    let bytes = mime
        .len()
        .checked_add(source.len())
        .ok_or(StdErrorKind::OutOfMemory)?;
    let credit = original.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
    let owner = Shared::try_new(original, || DataLease::from(credit))?;
    let mut owned_mime = String::new();
    owned_mime
        .try_reserve_exact(mime.len())
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    assert_eq!(owned_mime.capacity(), mime.len());
    owned_mime.push_str(mime);
    let mut data = Vec::new();
    data.try_reserve_exact(source.len())
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    assert_eq!(data.capacity(), source.len());
    data.extend_from_slice(source);
    Ok((owned_mime, data, owner))
}

fn branding(db: DatabaseConnection) -> Result<SqliteBranding, Box<dyn Error>> {
    let infrastructure = ByteBudget::try_new(2 * 1024 * 1024)?;
    let writer = SqliteWriter::start(db.clone(), db.clone(), Default::default(), &infrastructure)?;
    Ok(SqliteBranding::new(db, writer))
}

async fn database(
    url: &str,
    maximum_result: Option<usize>,
) -> Result<DatabaseConnection, Box<dyn Error>> {
    let mut options = ConnectOptions::new(url);
    options.max_connections(4).sqlx_logging(false);
    options.map_sqlx_sqlite_opts(move |options| {
        let options = options.busy_timeout(Duration::from_secs(5));
        match maximum_result {
            Some(limit) => options.max_result_bytes(limit),
            None => options,
        }
    });
    Ok(Database::connect(options).await?)
}

#[tokio::test]
async fn metadata_and_selected_asset_do_not_materialize_unrelated_blobs() -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let temporary = TempDir::new()?;
    let path = temporary.path().join("branding.db");
    InstalledSqlite::initialize_at(&path).await?;
    let url = format!("sqlite:{}", path.display());
    let db = database(&url, None).await?;
    let writer = branding(db.clone())?;
    let (title, owner) = admitted_title(&original, "bounded metadata")?;
    writer.update_title(title, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", &[7; 1024])?;
    writer.update_logo(mime, bytes, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/x-icon", &[8; 64 * 1024])?;
    writer.update_favicon(mime, bytes, &owner).await?;
    drop(owner);
    db.close().await?;

    let db = database(&url, Some(2048)).await?;
    let writer = branding(db.clone())?;
    let mut metadata_received = false;
    writer
        .metadata(&mut |view| {
            assert_eq!(view.title, "bounded metadata");
            metadata_received = true;
        })
        .await?;
    assert!(metadata_received);
    let mut logo_received = false;
    writer
        .asset(BrandingAssetKind::Logo, &mut |view| {
            assert_eq!(view.mime, "image/png");
            assert_eq!(view.bytes, &[7; 1024]);
            logo_received = true;
        })
        .await?;
    assert!(logo_received);
    let full = BrandingSnapshot::read(&db)
        .await
        .expect_err("full model must exceed the real result cap");
    assert!(
        matches!(full, DbErr::Query(RuntimeErr::SqlxError(ref error))
        if matches!(error.as_ref(), SqlxError::Decode(source)
            if matches!(source.downcast_ref::<SqliteResultLimitError>(),
                Some(SqliteResultLimitError::Bytes { limit: 2048 }))))
    );
    let mut favicon_received = false;
    let favicon = writer
        .asset(BrandingAssetKind::Favicon, &mut |_| favicon_received = true)
        .await
        .expect_err("selected large favicon must exceed the same result cap");
    assert!(!favicon_received);
    assert!(
        matches!(database_cause(&favicon), Some(DbErr::Query(RuntimeErr::SqlxError(error)))
        if matches!(error.as_ref(), SqlxError::Decode(source)
            if matches!(source.downcast_ref::<SqliteResultLimitError>(),
                Some(SqliteResultLimitError::Bytes { limit: 2048 }))))
    );

    // A mutation does not SELECT or RETURNING the existing oversized favicon.
    let (title, owner) = admitted_title(&original, "changed under the same result cap")?;
    writer.update_title(title, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/webp", &[9; 1024])?;
    writer.update_logo(mime, bytes, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", &[10; 64 * 1024])?;
    writer.update_favicon(mime, bytes, &owner).await?;
    drop(owner);
    assert_eq!(
        writer
            .select_metadata()
            .await?
            .ok_or("missing title")?
            .title()?,
        "changed under the same result cap"
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn borrowed_asset_keeps_one_snapshot_across_replacement_and_pool_close() -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let temporary = TempDir::new()?;
    let path = temporary.path().join("snapshot.db");
    InstalledSqlite::initialize_at(&path).await?;
    let url = format!("sqlite:{}", path.display());
    let db = database(&url, None).await?;
    let writer = branding(db.clone())?;
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", b"original")?;
    writer.update_logo(mime, bytes, &owner).await?;
    drop(owner);
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE branding SET updated_at='2001-01-01 00:00:00' WHERE id=1",
    ))
    .await?;
    let old = writer
        .select_asset(BrandingAssetKind::Logo)
        .await?
        .ok_or("missing old asset")?;
    let timestamp = old.updated_at()?;
    let (mime, bytes, owner) = admitted_asset(&original, "image/webp", b"replacement")?;
    writer.update_logo(mime, bytes, &owner).await?;
    drop(owner);
    let new = writer
        .select_asset(BrandingAssetKind::Logo)
        .await?
        .ok_or("missing new asset")?;
    assert_eq!(new.bytes()?, b"replacement");
    assert_eq!(new.mime()?, "image/webp");
    assert_ne!(new.updated_at()?, timestamp);
    db.close().await?;
    assert_eq!(old.bytes()?, b"original");
    assert_eq!(old.mime()?, "image/png");
    assert_eq!(old.updated_at()?, timestamp);
    drop((old, new));
    Ok(())
}

#[tokio::test]
async fn targeted_updates_preserve_other_columns_and_the_original_trigger_clock() -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let temporary = TempDir::new()?;
    let path = temporary.path().join("updates.db");
    InstalledSqlite::initialize_at(&path).await?;
    let url = format!("sqlite:{}", path.display());
    let db = database(&url, None).await?;
    let writer = branding(db.clone())?;
    let initial = BrandingSnapshot::read(&db)
        .await?
        .ok_or("missing initial row")?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE branding SET updated_at='2001-01-01 00:00:00' WHERE id=1",
    ))
    .await?;
    let (title, owner) = admitted_title(&original, &initial.app_title)?;
    writer.update_title(title, &owner).await?;
    drop(owner);
    let same = BrandingSnapshot::read(&db)
        .await?
        .ok_or("missing same-value update")?;
    assert_eq!(same.logo_bytes, initial.logo_bytes);
    assert_eq!(same.favicon_bytes, initial.favicon_bytes);
    assert_eq!(same.created_at, initial.created_at);
    let updated = same.updated_at.ok_or("trigger did not update timestamp")?;
    assert_eq!(updated.timestamp_subsec_nanos(), 0);
    assert!(updated.timestamp() > 978307200);

    let (title_data, title_owner) = admitted_title(&original, "concurrent title")?;
    let (logo_mime, logo_data, logo_owner) =
        admitted_asset(&original, "image/webp", b"concurrent logo")?;
    let (favicon_mime, favicon_data, favicon_owner) =
        admitted_asset(&original, "image/png", b"concurrent favicon")?;
    let (title, logo, favicon) = tokio::join!(
        writer.update_title(title_data, &title_owner),
        writer.update_logo(logo_mime, logo_data, &logo_owner),
        writer.update_favicon(favicon_mime, favicon_data, &favicon_owner),
    );
    title?;
    logo?;
    favicon?;
    drop((title_owner, logo_owner, favicon_owner));
    let row = BrandingSnapshot::read(&db)
        .await?
        .ok_or("missing concurrent update")?;
    assert_eq!(row.app_title, "concurrent title");
    assert_eq!(row.logo_mime, "image/webp");
    assert_eq!(row.logo_bytes, b"concurrent logo");
    assert_eq!(row.favicon_mime, "image/png");
    assert_eq!(row.favicon_bytes, b"concurrent favicon");
    assert_eq!(row.created_at, initial.created_at);
    let (mime, bytes, owner) = admitted_asset(&original, "image/webp", b"concurrent logo")?;
    writer.update_logo(mime, bytes, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", b"concurrent favicon")?;
    writer.update_favicon(mime, bytes, &owner).await?;
    drop(owner);

    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE branding SET updated_at=NULL WHERE id=1",
    ))
    .await?;
    let (title, owner) = admitted_title(&original, "null timestamp remains null")?;
    writer.update_title(title, &owner).await?;
    drop(owner);
    assert_eq!(
        writer
            .select_metadata()
            .await?
            .ok_or("missing null timestamp row")?
            .updated_at()?,
        None
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn missing_singleton_keeps_missing_entity_errors_without_upsert() -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let temporary = TempDir::new()?;
    let path = temporary.path().join("missing.db");
    InstalledSqlite::initialize_at(&path).await?;
    let url = format!("sqlite:{}", path.display());
    let db = database(&url, None).await?;
    let writer = branding(db.clone())?;
    let removed = db
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "DELETE FROM branding WHERE id=?",
            [BRANDING_SINGLETON_ID.into()],
        ))
        .await?;
    assert_eq!(removed.rows_affected(), 1);
    let (title, title_owner) = admitted_title(&original, "missing")?;
    let (logo_mime, logo_bytes, logo_owner) = admitted_asset(&original, "image/png", &[1])?;
    let (favicon_mime, favicon_bytes, favicon_owner) =
        admitted_asset(&original, "image/x-icon", &[2])?;
    let results = [
        writer.update_title(title, &title_owner).await,
        writer.update_logo(logo_mime, logo_bytes, &logo_owner).await,
        writer
            .update_favicon(favicon_mime, favicon_bytes, &favicon_owner)
            .await,
    ];
    drop((title_owner, logo_owner, favicon_owner));
    for result in results {
        assert!(
            matches!(result, Err(StorageError::EntityNotFound(ref name)) if name == "branding")
        );
    }
    assert!(writer.select_metadata().await?.is_none());
    assert!(writer
        .select_asset(BrandingAssetKind::Logo)
        .await?
        .is_none());
    assert!(writer
        .select_asset(BrandingAssetKind::Favicon)
        .await?
        .is_none());
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn mutation_errors_preserve_execution_acquisition_and_disconnected_categories() -> TestResult
{
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let temporary = TempDir::new()?;
    let path = temporary.path().join("errors.db");
    InstalledSqlite::initialize_at(&path).await?;
    let url = format!("sqlite:{}", path.display());
    let db = database(&url, None).await?;
    let writer = branding(db.clone())?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "CREATE TRIGGER branding_test_rejection BEFORE UPDATE OF app_title ON branding BEGIN SELECT RAISE(ABORT,'branding fixture rejection'); END",
    )).await?;
    let (title, owner) = admitted_title(&original, "rejected title")?;
    let rejected = writer
        .update_title(title, &owner)
        .await
        .expect_err("the real trigger must reject the mutation");
    drop(owner);
    assert!(matches!(
        database_cause(&rejected),
        Some(DbErr::Exec(RuntimeErr::SqlxError(error)))
            if matches!(error.as_ref(), SqlxError::Database(source)
                if source.code().as_deref() == Some("1811")
                    && source.message() == "branding fixture rejection")
    ));

    db.close_by_ref().await?;
    let (title, owner) = admitted_title(&original, "closed pool")?;
    let closed = writer
        .update_title(title, &owner)
        .await
        .expect_err("a closed pool must remain an acquisition error");
    drop(owner);
    assert!(matches!(
        database_cause(&closed),
        Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed))
    ));

    let disconnected = branding(DatabaseConnection::default())?;
    let (title, owner) = admitted_title(&original, "disconnected")?;
    let unavailable = disconnected
        .update_title(title, &owner)
        .await
        .expect_err("the disconnected sentinel must return an error without panicking");
    drop(owner);
    assert!(matches!(
        database_cause(&unavailable),
        Some(DbErr::Conn(RuntimeErr::Internal(message)))
            if message == "Disconnected"
    ));
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
