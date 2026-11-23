//! Real SQLite branding behavior with pre-admitted owned mutation parameters.

use ng_gateway_error::storage::StorageError;
use ng_gateway_models::entities::branding::Entity as Branding;
use ng_gateway_repository::branding::BrandingAssetKind;
use ng_gateway_repository::branding::BrandingRepository;
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
};
use sea_orm::{
    ConnAcquireErr, ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection,
    DbErr, EntityTrait, RuntimeErr, Statement,
};
use std::{error::Error, io, time::Duration};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

fn admitted_title(original: &ByteBudget, text: &str) -> io::Result<(String, Shared<DataLease>)> {
    let credit = original
        .reserve(text.len())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let owner = Shared::try_new(original, || DataLease::from(credit))?;
    let mut title = String::new();
    title
        .try_reserve_exact(text.len())
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    assert_eq!(title.capacity(), text.len());
    title.push_str(text);
    Ok((title, owner))
}

fn admitted_asset(
    original: &ByteBudget,
    mime: &str,
    source: &[u8],
) -> io::Result<(String, Vec<u8>, Shared<DataLease>)> {
    let bytes = mime
        .len()
        .checked_add(source.len())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let credit = original.reserve(bytes).ok_or(io::ErrorKind::OutOfMemory)?;
    let owner = Shared::try_new(original, || DataLease::from(credit))?;
    let mut owned_mime = String::new();
    owned_mime
        .try_reserve_exact(mime.len())
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    assert_eq!(owned_mime.capacity(), mime.len());
    owned_mime.push_str(mime);
    let mut data = Vec::new();
    data.try_reserve_exact(source.len())
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    assert_eq!(data.capacity(), source.len());
    data.extend_from_slice(source);
    Ok((owned_mime, data, owner))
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
    let url = format!(
        "sqlite:{}?mode=rwc",
        temporary.path().join("branding.db").display()
    );
    let db = database(&url, None).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    let (title, owner) = admitted_title(&original, "bounded metadata")?;
    BrandingRepository::update_title(&db, title, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", &[7; 1024])?;
    BrandingRepository::update_logo(&db, mime, bytes, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/x-icon", &[8; 64 * 1024])?;
    BrandingRepository::update_favicon(&db, mime, bytes, &owner).await?;
    drop(owner);
    db.close().await?;

    let db = database(&url, Some(2048)).await?;
    let metadata = BrandingRepository::metadata(&db)
        .await?
        .ok_or("missing metadata")?;
    assert_eq!(metadata.title()?, "bounded metadata");
    drop(metadata);
    let logo = BrandingRepository::asset(&db, BrandingAssetKind::Logo)
        .await?
        .ok_or("missing logo")?;
    assert_eq!(logo.mime()?, "image/png");
    assert_eq!(logo.bytes()?, &[7; 1024]);
    drop(logo);
    let full = Branding::find_by_id(1)
        .one(&db)
        .await
        .expect_err("full model must exceed the real result cap");
    assert!(
        matches!(full, DbErr::Query(RuntimeErr::SqlxError(ref error))
        if matches!(error.as_ref(), sea_orm::sqlx::Error::Decode(source)
            if matches!(source.downcast_ref::<sea_orm::sqlx::sqlite::SqliteResultLimitError>(),
                Some(sea_orm::sqlx::sqlite::SqliteResultLimitError::Bytes { limit: 2048 }))))
    );
    let favicon = BrandingRepository::asset(&db, BrandingAssetKind::Favicon)
        .await
        .expect_err("selected large favicon must exceed the same result cap");
    assert!(
        matches!(favicon, StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(ref error)))
        if matches!(error.as_ref(), sea_orm::sqlx::Error::Decode(source)
            if matches!(source.downcast_ref::<sea_orm::sqlx::sqlite::SqliteResultLimitError>(),
                Some(sea_orm::sqlx::sqlite::SqliteResultLimitError::Bytes { limit: 2048 }))))
    );

    // A mutation does not SELECT or RETURNING the existing oversized favicon.
    let (title, owner) = admitted_title(&original, "changed under the same result cap")?;
    BrandingRepository::update_title(&db, title, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/webp", &[9; 1024])?;
    BrandingRepository::update_logo(&db, mime, bytes, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", &[10; 64 * 1024])?;
    BrandingRepository::update_favicon(&db, mime, bytes, &owner).await?;
    drop(owner);
    assert_eq!(
        BrandingRepository::metadata(&db)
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
    let url = format!(
        "sqlite:{}?mode=rwc",
        temporary.path().join("snapshot.db").display()
    );
    let db = database(&url, None).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", b"original")?;
    BrandingRepository::update_logo(&db, mime, bytes, &owner).await?;
    drop(owner);
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE branding SET updated_at='2001-01-01 00:00:00' WHERE id=1",
    ))
    .await?;
    let old = BrandingRepository::asset(&db, BrandingAssetKind::Logo)
        .await?
        .ok_or("missing old asset")?;
    let timestamp = old.updated_at()?;
    let (mime, bytes, owner) = admitted_asset(&original, "image/webp", b"replacement")?;
    BrandingRepository::update_logo(&db, mime, bytes, &owner).await?;
    drop(owner);
    let new = BrandingRepository::asset(&db, BrandingAssetKind::Logo)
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
    let url = format!(
        "sqlite:{}?mode=rwc",
        temporary.path().join("updates.db").display()
    );
    let db = database(&url, None).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    let initial = Branding::find_by_id(1)
        .one(&db)
        .await?
        .ok_or("missing initial row")?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE branding SET updated_at='2001-01-01 00:00:00' WHERE id=1",
    ))
    .await?;
    let (title, owner) = admitted_title(&original, &initial.app_title)?;
    BrandingRepository::update_title(&db, title, &owner).await?;
    drop(owner);
    let same = Branding::find_by_id(1)
        .one(&db)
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
        BrandingRepository::update_title(&db, title_data, &title_owner),
        BrandingRepository::update_logo(&db, logo_mime, logo_data, &logo_owner),
        BrandingRepository::update_favicon(&db, favicon_mime, favicon_data, &favicon_owner),
    );
    title?;
    logo?;
    favicon?;
    drop((title_owner, logo_owner, favicon_owner));
    let row = Branding::find_by_id(1)
        .one(&db)
        .await?
        .ok_or("missing concurrent update")?;
    assert_eq!(row.app_title, "concurrent title");
    assert_eq!(row.logo_mime, "image/webp");
    assert_eq!(row.logo_bytes, b"concurrent logo");
    assert_eq!(row.favicon_mime, "image/png");
    assert_eq!(row.favicon_bytes, b"concurrent favicon");
    assert_eq!(row.created_at, initial.created_at);
    let (mime, bytes, owner) = admitted_asset(&original, "image/webp", b"concurrent logo")?;
    BrandingRepository::update_logo(&db, mime, bytes, &owner).await?;
    drop(owner);
    let (mime, bytes, owner) = admitted_asset(&original, "image/png", b"concurrent favicon")?;
    BrandingRepository::update_favicon(&db, mime, bytes, &owner).await?;
    drop(owner);

    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE branding SET updated_at=NULL WHERE id=1",
    ))
    .await?;
    let (title, owner) = admitted_title(&original, "null timestamp remains null")?;
    BrandingRepository::update_title(&db, title, &owner).await?;
    drop(owner);
    assert_eq!(
        BrandingRepository::metadata(&db)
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
    let url = format!(
        "sqlite:{}?mode=rwc",
        temporary.path().join("missing.db").display()
    );
    let db = database(&url, None).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    Branding::delete_by_id(1).exec(&db).await?;
    let (title, title_owner) = admitted_title(&original, "missing")?;
    let (logo_mime, logo_bytes, logo_owner) = admitted_asset(&original, "image/png", &[1])?;
    let (favicon_mime, favicon_bytes, favicon_owner) =
        admitted_asset(&original, "image/x-icon", &[2])?;
    let results = [
        BrandingRepository::update_title(&db, title, &title_owner).await,
        BrandingRepository::update_logo(&db, logo_mime, logo_bytes, &logo_owner).await,
        BrandingRepository::update_favicon(&db, favicon_mime, favicon_bytes, &favicon_owner).await,
    ];
    drop((title_owner, logo_owner, favicon_owner));
    for result in results {
        assert!(
            matches!(result, Err(StorageError::EntityNotFound(ref name)) if name == "branding")
        );
    }
    assert!(BrandingRepository::metadata(&db).await?.is_none());
    assert!(BrandingRepository::asset(&db, BrandingAssetKind::Logo)
        .await?
        .is_none());
    assert!(BrandingRepository::asset(&db, BrandingAssetKind::Favicon)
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
    let url = format!(
        "sqlite:{}?mode=rwc",
        temporary.path().join("errors.db").display()
    );
    let db = database(&url, None).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "CREATE TRIGGER branding_test_rejection BEFORE UPDATE OF app_title ON branding BEGIN SELECT RAISE(ABORT,'branding fixture rejection'); END",
    )).await?;
    let (title, owner) = admitted_title(&original, "rejected title")?;
    let rejected = BrandingRepository::update_title(&db, title, &owner)
        .await
        .expect_err("the real trigger must reject the mutation");
    drop(owner);
    assert!(matches!(
        rejected,
        StorageError::DBError(DbErr::Exec(RuntimeErr::SqlxError(ref error)))
            if matches!(error.as_ref(), sea_orm::sqlx::Error::Database(source)
                if source.code().as_deref() == Some("1811")
                    && source.message() == "branding fixture rejection")
    ));

    db.close_by_ref().await?;
    let (title, owner) = admitted_title(&original, "closed pool")?;
    let closed = BrandingRepository::update_title(&db, title, &owner)
        .await
        .expect_err("a closed pool must remain an acquisition error");
    drop(owner);
    assert!(matches!(
        closed,
        StorageError::DBError(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed))
    ));

    let disconnected = DatabaseConnection::default();
    let (title, owner) = admitted_title(&original, "disconnected")?;
    let unavailable = BrandingRepository::update_title(&disconnected, title, &owner)
        .await
        .expect_err("the disconnected sentinel must return an error without panicking");
    drop(owner);
    assert!(matches!(
        unavailable,
        StorageError::DBError(DbErr::Conn(RuntimeErr::Internal(ref message)))
            if message == "Disconnected"
    ));
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
