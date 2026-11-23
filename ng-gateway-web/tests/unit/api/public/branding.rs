//! Real SQLite and Web ownership tests for the branding response helper.
//! The owned title is admitted before construction and moved without a clone.
//!
//! Include as a child test module of `api::public::branding`. The test route below
//! injects a real database; it does not exercise the global NGAppContext or claim
//! coverage of the production route registration or multipart upload admission.

use super::{asset_response, BRANDING_FAVICON_URL, BRANDING_LOGO_URL};
use crate::ingress::owner::{Direction, Origin, Owner};
use actix_web::{
    body::MessageBody,
    dev::Decompress,
    error::PayloadError,
    http::{header, StatusCode},
    middleware::{from_fn, Compress},
    test, web, App, HttpRequest, HttpResponse,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use ng_gateway_error::{storage::StorageError, web::WebError, WebResult};
use ng_gateway_models::domain::branding::BrandingPublicConfig;
use ng_gateway_repository::branding::{BrandingAssetKind, BrandingRepository};
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, output::Output, ByteBudget, DataLease},
    allocation::{Buffer as OwnedBuffer, Shared},
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    },
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, RuntimeErr, SqlxSqliteConnector,
};
use std::{io, time::Instant};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

tokio::task_local! {
    static TEST_EXECUTION: RuntimeContext;
}

/// The supported Actix hook owns the exact runtime that mints the test context.
struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}

impl OwnedSystem {
    fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("branding test process domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("branding test runtime owner")
        .into();
        Self {
            runtime: actix_web::rt::System::with_tokio_rt(move || runtime),
            execution,
        }
    }

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

/// The normal Web owner supplies real request/output/native-work ownership.
fn web_owner() -> io::Result<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(io::Error::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}

struct ResponseOwner {
    owner: Shared<Owner>,
    output: Output,
}

impl ResponseOwner {
    fn new() -> io::Result<Self> {
        let owner = web_owner()?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        let output = Origin::output(&origin, Direction::Output)?;
        Ok(Self { owner, output })
    }

    async fn shutdown(self) -> io::Result<()> {
        let Self { owner, output } = self;
        drop(output);
        owner.stop().await
    }
}

/// SQLx uses the actual native join owner and a distinct retained-row data budget.
struct DatabaseFixture {
    db: DatabaseConnection,
    native: NativeJoinScope,
    rows: ByteBudget,
}

impl DatabaseFixture {
    async fn new(logo: &[u8], favicon: &[u8], updated_at: Option<&str>) -> TestResult<Self> {
        let native = TEST_EXECUTION.with(|execution| {
            NativeJoinScope::new(execution.handle(), execution.allocation_budget(), 2)
        })?;
        let rows = ByteBudget::try_new(64 * 1024)?;
        let options = "sqlite::memory:"
            .parse::<SqliteConnectOptions>()?
            .admitted_on(&native)
            .row_data_budget(&rows)
            .max_value_bytes(1024 * 1024)
            .max_result_rows(4)
            .max_result_bytes(64 * 1024);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
        let initializer = ng_gateway_models::initializer::initializers()
            .into_iter()
            .find(|initializer| initializer.name() == "branding")
            .ok_or_else(|| io::Error::other("branding schema initializer missing"))?;
        db.execute(&initializer.to_create_table_stmt(DatabaseBackend::Sqlite))
            .await?;
        sqlx::query(
            "INSERT INTO branding(id,app_title,logo_mime,logo_bytes,favicon_mime,\
             favicon_bytes,updated_at) VALUES(1,'fixture','image/png',?,'image/x-icon',?,?)",
        )
        .bind(logo)
        .bind(favicon)
        .bind(updated_at)
        .execute(db.get_sqlite_connection_pool())
        .await?;
        Ok(Self { db, native, rows })
    }

    /// Explicit timestamps make the same-snapshot assertion independent of wall time.
    async fn replace_logo(&self, mime: &str, bytes: &[u8], updated_at: Option<&str>) -> TestResult {
        sqlx::query("UPDATE branding SET logo_mime=?,logo_bytes=?,updated_at=? WHERE id=1")
            .bind(mime)
            .bind(bytes)
            .bind(updated_at)
            .execute(self.db.get_sqlite_connection_pool())
            .await?;
        Ok(())
    }

    async fn close(self) -> TestResult {
        let Self { db, native, rows } = self;
        db.close().await?;
        native.shutdown().await?;
        assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}

/// Pressure is real retained data, not an assumed private allocator cell size.
fn occupy_except(original: &ByteBudget, remaining: usize) -> io::Result<OwnedBuffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .and_then(|available| available.checked_sub(remaining))
        .ok_or(io::ErrorKind::InvalidInput)?;
    OwnedBuffer::try_new(original, bytes, |_| 0)
}

/// Extract the actual Bytes body, preserving its backing owner rather than copying it.
fn response_bytes(response: HttpResponse) -> io::Result<Bytes> {
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("branding helper did not return its native Bytes body"))
}

/// Row refusal and output growth refusal recover in their own original domains.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_row_and_output_budgets_refuse_recover_and_follow_last_alias() -> TestResult {
    let expected = vec![0x5a; 8192];
    let database = DatabaseFixture::new(&expected, b"icon", Some("1970-01-01 00:00:01")).await?;
    let row_baseline = database.rows.used_bytes();
    assert_eq!(row_baseline, ByteBudget::control_bytes()?);
    let row_pressure = occupy_except(&database.rows, 0)?;
    let refused = BrandingRepository::asset(&database.db, BrandingAssetKind::Logo).await;
    assert!(matches!(
        refused,
        Err(StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(error))))
            if matches!(error.as_ref(), sqlx::Error::Decode(cause)
                if matches!(cause.downcast_ref::<sqlx::sqlite::SqliteResultLimitError>(),
                    Some(sqlx::sqlite::SqliteResultLimitError::RetainedData { .. })))
    ));
    drop(row_pressure);
    assert_eq!(database.rows.used_bytes(), row_baseline);
    let asset = BrandingRepository::asset(&database.db, BrandingAssetKind::Logo)
        .await?
        .ok_or_else(|| io::Error::other("branding asset missing"))?;
    let retained_row = database.rows.used_bytes();
    assert!(retained_row >= row_baseline + expected.len());

    let response_owner = ResponseOwner::new()?;
    let original = response_owner.owner.allocation_budget().clone();
    let output_baseline = original.used_bytes();
    let request = test::TestRequest::with_uri("/branding/logo").to_http_request();

    // Buffer starts with 128 bytes and admits replacement before releasing them.
    let refused_pressure = occupy_except(&original, expected.len() + 127)?;
    let pressured = original.used_bytes();
    let refused = response_owner
        .output
        .clone()
        .sync_scope(|| asset_response(&request, &asset, "public, max-age=3600"))?;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        refused
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        &response_bytes(refused)?[..],
        br#"{"message":"Too many requests"}"#
    );
    assert_eq!(original.used_bytes(), pressured);
    assert_eq!(database.rows.used_bytes(), retained_row);
    drop(refused_pressure);
    assert_eq!(original.used_bytes(), output_baseline);

    let accepted_pressure = occupy_except(&original, expected.len() + 128)?;
    let accepted = response_owner
        .output
        .clone()
        .sync_scope(|| asset_response(&request, &asset, "public, max-age=3600"))?;
    assert_eq!(accepted.status(), StatusCode::OK);
    let bytes = response_bytes(accepted)?;
    assert_eq!(&bytes[..], expected.as_slice());
    drop(accepted_pressure);
    assert_eq!(original.used_bytes(), output_baseline + expected.len());
    drop(asset);
    assert_eq!(database.rows.used_bytes(), row_baseline);

    let clone = bytes.clone();
    let slice = bytes.slice(17..31);
    drop(bytes);
    assert_eq!(original.used_bytes(), output_baseline + expected.len());
    drop(clone);
    assert_eq!(original.used_bytes(), output_baseline + expected.len());
    assert_eq!(&slice[..], &expected[17..31]);
    drop(slice);
    assert_eq!(original.used_bytes(), output_baseline);
    response_owner.shutdown().await?;
    database.close().await
}

/// ETag, MIME and body come from one row; 304 and empty bodies allocate no image buffer.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_snapshot_cache_null_timestamp_and_empty_body_keep_wire_semantics() -> TestResult {
    let database = DatabaseFixture::new(b"old-logo", b"", Some("1970-01-01 00:00:01")).await?;
    let old = BrandingRepository::asset(&database.db, BrandingAssetKind::Logo)
        .await?
        .ok_or_else(|| io::Error::other("old logo missing"))?;
    database
        .replace_logo("image/webp", b"new-logo-body", Some("1970-01-01 00:00:02"))
        .await?;
    let response_owner = ResponseOwner::new()?;
    let original = response_owner.owner.allocation_budget().clone();
    let output_baseline = original.used_bytes();
    let request = test::TestRequest::with_uri("/branding/logo").to_http_request();
    let response = response_owner
        .output
        .clone()
        .sync_scope(|| asset_response(&request, &old, "public, max-age=3600"))?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=3600")
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some("W/\"1000-8\"")
    );
    assert_eq!(&response_bytes(response)?[..], b"old-logo");
    assert_eq!(original.used_bytes(), output_baseline);

    let current = BrandingRepository::asset(&database.db, BrandingAssetKind::Logo)
        .await?
        .ok_or_else(|| io::Error::other("new logo missing"))?;
    let response = response_owner
        .output
        .clone()
        .sync_scope(|| asset_response(&request, &current, "public, max-age=3600"))?;
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/webp")
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some("W/\"2000-13\"")
    );
    assert_eq!(&response_bytes(response)?[..], b"new-logo-body");

    let conditional = test::TestRequest::with_uri("/branding/logo")
        .insert_header((header::IF_NONE_MATCH, "W/\"1000-8\""))
        .to_http_request();
    let pressure = occupy_except(&original, 0)?;
    let response = response_owner
        .output
        .clone()
        .sync_scope(|| asset_response(&conditional, &old, "public, max-age=3600"))?;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some("W/\"1000-8\"")
    );
    assert!(response_bytes(response)?.is_empty());
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);
    assert_eq!(original.used_bytes(), output_baseline);
    drop((old, current));

    sqlx::query("UPDATE branding SET updated_at=NULL WHERE id=1")
        .execute(database.db.get_sqlite_connection_pool())
        .await?;
    let empty = BrandingRepository::asset(&database.db, BrandingAssetKind::Favicon)
        .await?
        .ok_or_else(|| io::Error::other("favicon missing"))?;
    assert!(empty.updated_at()?.is_none());
    let request = test::TestRequest::with_uri("/branding/favicon.ico").to_http_request();
    let pressure = occupy_except(&original, 0)?;
    let response = response_owner
        .output
        .clone()
        .sync_scope(|| asset_response(&request, &empty, "no-cache"))?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/x-icon")
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some("W/\"0-0\"")
    );
    assert!(response_bytes(response)?.is_empty());
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);
    drop(empty);
    assert_eq!(original.used_bytes(), output_baseline);
    response_owner.shutdown().await?;
    database.close().await
}

/// This test-only route uses the production response helper and real repository.
async fn fixture_logo(
    request: HttpRequest,
    db: web::Data<DatabaseConnection>,
) -> WebResult<HttpResponse> {
    let asset = BrandingRepository::asset(db.get_ref(), BrandingAssetKind::Logo)
        .await?
        .ok_or_else(|| WebError::InternalError("fixture branding missing".into()))?;
    asset_response(&request, &asset, "public, max-age=3600")
}

/// This metadata fixture follows the real borrowed DTO and admitted JSON writer path.
async fn fixture_metadata(db: web::Data<DatabaseConnection>) -> WebResult<HttpResponse> {
    let metadata = BrandingRepository::metadata(db.get_ref())
        .await?
        .ok_or_else(|| WebError::InternalError("fixture branding missing".into()))?;
    let body = BrandingPublicConfig {
        title: metadata.title()?,
        logo_url: BRANDING_LOGO_URL,
        favicon_url: BRANDING_FAVICON_URL,
        updated_at: metadata.updated_at()?,
    };
    ng_gateway_error::web::json_response(
        Output::current()?,
        HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-cache")),
        &body,
    )
    .map_err(WebError::from)
}

/// Real Compress preserves supported image MIME and encodes the public metadata JSON.
/// The small legal title exercises the inline codec path; SQLite still uses real native joins.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_real_compress_pipeline_preserves_body_and_native_owner() -> TestResult {
    let source = vec![0x4f; 8192];
    let database = DatabaseFixture::new(&source, b"icon", None).await?;
    let original = TEST_EXECUTION.with(|execution| execution.allocation_budget().clone());
    let title_bytes = "界".len() * 128;
    let credit = original
        .reserve(title_bytes)
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let title_owner = Shared::try_new(&original, move || DataLease::from(credit))?;
    let mut title = String::new();
    title.try_reserve_exact(title_bytes)?;
    assert_eq!(title.capacity(), title_bytes);
    for _ in 0..128 {
        title.push('界');
    }
    BrandingRepository::update_title(&database.db, title, &title_owner).await?;
    drop(title_owner);
    let row_baseline = database.rows.used_bytes();
    let owner = web_owner()?;
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .app_data(web::Data::new(database.db.clone()))
            .service(
                web::resource("/fixture-branding-logo")
                    .wrap(from_fn(crate::ingress::bind_output))
                    .wrap(Compress::default())
                    .wrap(from_fn(crate::ingress::capture_arrival))
                    .route(web::get().to(fixture_logo)),
            )
            .service(
                web::resource("/fixture-branding.json")
                    .wrap(from_fn(crate::ingress::bind_output))
                    .wrap(Compress::default())
                    .wrap(from_fn(crate::ingress::capture_arrival))
                    .route(web::get().to(fixture_metadata)),
            ),
    )
    .await;

    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/fixture-branding-logo")
            .insert_header((header::ACCEPT_ENCODING, "gzip"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(&test::read_body(response).await[..], source.as_slice());
    assert_eq!(database.rows.used_bytes(), row_baseline);

    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/fixture-branding.json")
            .insert_header((header::ACCEPT_ENCODING, "gzip"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok()),
        Some("gzip")
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    let headers = response.headers().clone();
    let compressed = test::read_body(response).await;
    assert!(!compressed.is_empty());
    assert_eq!(database.rows.used_bytes(), row_baseline);

    // Use the existing public decoder; no new codec dependency or hand-written parser.
    let decoded = {
        let mut decoder = Decompress::from_headers(
            stream::iter([Ok::<Bytes, PayloadError>(compressed)]),
            &headers,
        );
        let mut decoded = Vec::new();
        while let Some(chunk) = decoder.next().await {
            let chunk = chunk?;
            assert!(decoded.len() + chunk.len() <= 2048);
            decoded.extend_from_slice(&chunk);
        }
        decoded
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&decoded)?,
        serde_json::json!({
            "title": "界".repeat(128),
            "logoUrl": BRANDING_LOGO_URL,
            "faviconUrl": BRANDING_FAVICON_URL,
            "updatedAt": null,
        })
    );
    drop(app);
    // Drain the real Web owner before closing SQLite and joining its native worker.
    owner.stop().await?;
    database.close().await
}
