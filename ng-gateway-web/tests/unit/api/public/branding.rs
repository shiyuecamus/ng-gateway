//! The installed branding reader and its original Web response ownership.

use super::{
    asset_response, configure_public_branding_routes, BRANDING_FAVICON_URL, BRANDING_LOGO_URL,
};
use crate::{
    ingress::owner::{Direction, Origin, Owner},
    BrandingReads,
};
use actix_web::{
    body::MessageBody,
    dev::Decompress,
    error::PayloadError,
    http::{header, StatusCode},
    rt::{System, SystemRunner},
    test, web, App, HttpResponse,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use ng_gateway_domain::{
    lifecycle::ApplicationReadiness,
    ports::branding::{BrandingAssetKind, BrandingAssetView, BrandingReader},
    settings::Sqlite,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{
    admission::{output::Output, ByteBudget},
    allocation::{Buffer as OwnedBuffer, Shared},
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_test_support::sqlite::{sqlite_row_limit, InstalledSqlite};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteResultLimitError, SqliteRow},
        Connection,
    },
    DatabaseConnection,
};
use serde_json::Value;
use sqlx::Error as SqlxError;
use std::{
    error::Error as StdError,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    time::Instant,
};
use test::TestRequest;
use tokio::runtime::{Builder, Runtime};
use web::Data;

type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

tokio::task_local! {
    static TEST_EXECUTION: RuntimeContext;
}

/// The supported Actix hook owns the exact runtime that mints the test context.
struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}

impl OwnedSystem {
    fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("branding test process domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("branding test runtime owner")
                .into();
        Self {
            runtime: System::with_tokio_rt(move || runtime),
            execution,
        }
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

/// The normal Web owner supplies real request/output/native-work ownership.
fn web_owner() -> StdResult<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(IoError::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}

struct ResponseOwner {
    owner: Shared<Owner>,
    output: Output,
}

impl ResponseOwner {
    fn new() -> StdResult<Self> {
        let owner = web_owner()?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        let output = Origin::output(&origin, Direction::Output)?;
        Ok(Self { owner, output })
    }

    async fn shutdown(self) -> StdResult<()> {
        let Self { owner, output } = self;
        drop(output);
        owner.stop().await
    }
}

const ROW_BUDGET_BYTES: usize = 1024 * 1024;

/// The production installation owns the native scope, its pool and the retained-row domain.
struct DatabaseFixture {
    repository: SqliteRepository,
    db: DatabaseConnection,
    seed_db: DatabaseConnection,
    probe_bytes: i64,
    _installed: InstalledSqlite,
}

impl DatabaseFixture {
    async fn new(logo: &[u8], favicon: &[u8], updated_at: Option<&str>) -> TestResult<Self> {
        let installed = InstalledSqlite::new().await?;
        let path = installed
            .path()
            .to_str()
            .ok_or("SQLite test path is not UTF-8")?;
        let config = Sqlite {
            path: path.into(),
            max_read_connections: 1,
            max_value_bytes: u32::try_from(ROW_BUDGET_BYTES)?,
            max_result_bytes: ROW_BUDGET_BYTES,
            result_storage_bytes: ROW_BUDGET_BYTES,
            ..Sqlite::default()
        };
        let original = TEST_EXECUTION.with(|execution| execution.allocation_budget().clone());
        let (repository, db) =
            InstalledSqlite::open_with_reader_pool(&config, original, [0x41; 32].into()).await?;
        let seed_db = InstalledSqlite::fixture_connection(&config).await?;
        let updated = sqlx::query(
            "UPDATE branding SET app_title='fixture',logo_mime='image/png',logo_bytes=?,\
             favicon_mime='image/x-icon',favicon_bytes=?,updated_at=? WHERE id=1",
        )
        .bind(logo)
        .bind(favicon)
        .bind(updated_at)
        .execute(seed_db.get_sqlite_connection_pool())
        .await?;
        assert_eq!(updated.rows_affected(), 1);
        let probe_bytes = Self::find_row_boundary(&db).await?;
        Self::worker_fence(&db).await?;
        Ok(Self {
            repository,
            db,
            seed_db,
            probe_bytes,
            _installed: installed,
        })
    }

    /// Calibrate the maximum physically retained row with the actual installed pool.
    async fn find_row_boundary(db: &DatabaseConnection) -> TestResult<i64> {
        let mut admitted = i64::try_from(ROW_BUDGET_BYTES - 4096)?;
        let mut refused = i64::try_from(ROW_BUDGET_BYTES)?;
        while refused - admitted > 1 {
            let probe = admitted + (refused - admitted) / 2;
            match Self::probe_row(db, probe).await {
                Ok(row) => {
                    drop(row);
                    admitted = probe;
                }
                Err(SqlxError::Decode(cause))
                    if matches!(
                        cause.downcast_ref::<SqliteResultLimitError>(),
                        Some(SqliteResultLimitError::RetainedData {
                            limit: ROW_BUDGET_BYTES
                        })
                    ) =>
                {
                    refused = probe
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(admitted)
    }

    async fn probe_row(db: &DatabaseConnection, bytes: i64) -> Result<SqliteRow, SqlxError> {
        sqlx::query("SELECT zeroblob(?)")
            .bind(bytes)
            .fetch_one(db.get_sqlite_connection_pool())
            .await
    }

    /// Synchronize the installed single connection before observing process allocation credit.
    async fn worker_fence(db: &DatabaseConnection) -> TestResult {
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        // The native worker replies to Ping after retiring the preceding result sender.
        connection.ping().await?;
        Ok(())
    }

    /// Hold an actual row in the same private budget used by the installed branding reader.
    async fn retain_row(&self) -> TestResult<SqliteRow> {
        Self::probe_row(&self.db, self.probe_bytes)
            .await
            .map_err(Into::into)
    }

    /// Explicit timestamps make the same-snapshot assertion independent of wall time.
    async fn replace_logo(&self, mime: &str, bytes: &[u8], updated_at: Option<&str>) -> TestResult {
        let updated =
            sqlx::query("UPDATE branding SET logo_mime=?,logo_bytes=?,updated_at=? WHERE id=1")
                .bind(mime)
                .bind(bytes)
                .bind(updated_at)
                .execute(self.seed_db.get_sqlite_connection_pool())
                .await?;
        assert_eq!(updated.rows_affected(), 1);
        Ok(())
    }

    async fn close(self) -> TestResult {
        self.repository.close().await.map_err(Into::into)
    }
}

/// Use the installed borrowing port and finish the synchronous output before its row retires.
async fn receive_asset<R>(
    reader: &dyn BrandingReader,
    kind: BrandingAssetKind,
    mut receive: impl for<'a> FnMut(BrandingAssetView<'a>) -> TestResult<R>,
) -> TestResult<R> {
    let mut result = None;
    reader
        .asset(kind, &mut |view| {
            assert!(
                result.is_none(),
                "the selected singleton was received twice"
            );
            result = Some(receive(view));
        })
        .await?;
    result.ok_or_else(|| IoError::other("branding asset missing"))?
}

/// Pressure is real retained data, not an assumed private allocator cell size.
fn occupy_except(original: &ByteBudget, remaining: usize) -> StdResult<OwnedBuffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .and_then(|available| available.checked_sub(remaining))
        .ok_or(StdErrorKind::InvalidInput)?;
    OwnedBuffer::try_new(original, bytes, |_| 0)
}

/// Extract the actual Bytes body, preserving its backing owner rather than copying it.
fn response_bytes(response: HttpResponse) -> StdResult<Bytes> {
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("branding helper did not return its native Bytes body"))
}

/// Row refusal and output growth refusal recover in their own original domains.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_row_and_output_budgets_refuse_recover_and_follow_last_alias() -> TestResult {
    let expected = vec![0x5a; 8192];
    let database = DatabaseFixture::new(&expected, b"icon", Some("1970-01-01 00:00:01")).await?;
    let reader = database.repository.branding_reader();
    let row_pressure = database.retain_row().await?;
    let mut received = false;
    let refused = reader
        .asset(BrandingAssetKind::Logo, &mut |_| received = true)
        .await;
    assert!(!received);
    assert!(matches!(
        refused,
        Err(error) if matches!(sqlite_row_limit(&error),
            Some(SqliteResultLimitError::RetainedData { limit: ROW_BUDGET_BYTES }))
    ));
    drop(row_pressure);
    let updated_at = receive_asset(reader.as_ref(), BrandingAssetKind::Logo, |asset| {
        assert_eq!(asset.bytes, expected.as_slice());
        assert_eq!(asset.mime, "image/png");
        assert_eq!(
            asset.updated_at.map(|value| value.timestamp_millis()),
            Some(1000)
        );
        Ok(asset.updated_at)
    })
    .await?;
    // The worker can still own the result sender after the selected row is released.
    DatabaseFixture::worker_fence(&database.db).await?;

    let response_owner = ResponseOwner::new()?;
    let output = &response_owner.output;
    let original = response_owner.owner.allocation_budget().clone();
    let request = TestRequest::with_uri("/branding/logo").to_http_request();
    let output_baseline = original.used_bytes();
    // Reuse the verified fixture to measure the output boundary without concurrent SQLite work.
    let view = || BrandingAssetView {
        bytes: &expected,
        mime: "image/png",
        updated_at,
    };
    // Buffer starts with 128 bytes and admits replacement before releasing them.
    let refused_pressure = occupy_except(&original, expected.len() + 127)?;
    let pressured = original.used_bytes();
    assert_eq!(original.limit() - pressured, expected.len() + 127);
    let refused = output
        .clone()
        .sync_scope(|| asset_response(&request, view(), "public, max-age=3600"))?;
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
    drop(refused_pressure);
    assert_eq!(original.used_bytes(), output_baseline);

    let accepted_pressure = occupy_except(&original, expected.len() + 128)?;
    assert_eq!(
        original.limit() - original.used_bytes(),
        expected.len() + 128
    );
    let accepted = output
        .clone()
        .sync_scope(|| asset_response(&request, view(), "public, max-age=3600"))?;
    assert_eq!(accepted.status(), StatusCode::OK);
    let bytes = response_bytes(accepted)?;
    assert_eq!(&bytes[..], expected.as_slice());
    drop(accepted_pressure);
    assert_eq!(original.used_bytes(), output_baseline + expected.len());

    // The response still owns its bytes, but the original SQLite domain can admit pressure again.
    drop(database.retain_row().await?);
    DatabaseFixture::worker_fence(&database.db).await?;
    let clone = bytes.clone();
    let slice = bytes.slice(17..31);
    drop(bytes);
    assert_eq!(original.used_bytes(), output_baseline + expected.len());
    drop(clone);
    assert_eq!(original.used_bytes(), output_baseline + expected.len());
    assert_eq!(&slice[..], &expected[17..31]);
    drop(slice);
    assert_eq!(original.used_bytes(), output_baseline);
    drop(reader);
    response_owner.shutdown().await?;
    database.close().await
}

/// ETag, MIME and body come from one row; 304 and empty bodies allocate no image buffer.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_snapshot_cache_null_timestamp_and_empty_body_keep_wire_semantics() -> TestResult {
    let database = DatabaseFixture::new(b"old-logo", b"", Some("1970-01-01 00:00:01")).await?;
    let reader = database.repository.branding_reader();
    let response_owner = ResponseOwner::new()?;
    let output = &response_owner.output;
    let original = response_owner.owner.allocation_budget().clone();
    let output_baseline = original.used_bytes();
    let request = TestRequest::with_uri("/branding/logo").to_http_request();
    let response = receive_asset(reader.as_ref(), BrandingAssetKind::Logo, |view| {
        output
            .clone()
            .sync_scope(|| asset_response(&request, view, "public, max-age=3600"))
            .map_err(Into::into)
    })
    .await?;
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
    DatabaseFixture::worker_fence(&database.db).await?;
    assert_eq!(original.used_bytes(), output_baseline);

    let conditional = TestRequest::with_uri("/branding/logo")
        .insert_header((header::IF_NONE_MATCH, "W/\"1000-8\""))
        .to_http_request();
    let verify_not_modified = |view: BrandingAssetView<'_>| -> TestResult {
        let response = output
            .clone()
            .sync_scope(|| asset_response(&conditional, view, "public, max-age=3600"))?;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            response
                .headers()
                .get(header::ETAG)
                .and_then(|value| value.to_str().ok()),
            Some("W/\"1000-8\"")
        );
        assert!(response_bytes(response)?.is_empty());
        Ok(())
    };
    let updated_at = receive_asset(reader.as_ref(), BrandingAssetKind::Logo, |view| {
        assert_eq!(view.bytes, b"old-logo");
        assert_eq!(view.mime, "image/png");
        let updated_at = view.updated_at;
        verify_not_modified(view)?;
        Ok(updated_at)
    })
    .await?;
    DatabaseFixture::worker_fence(&database.db).await?;
    assert_eq!(original.used_bytes(), output_baseline);
    let pressure = occupy_except(&original, 0)?;
    verify_not_modified(BrandingAssetView {
        bytes: b"old-logo",
        mime: "image/png",
        updated_at,
    })?;
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);
    assert_eq!(original.used_bytes(), output_baseline);

    database
        .replace_logo("image/webp", b"new-logo-body", Some("1970-01-01 00:00:02"))
        .await?;
    let response = receive_asset(reader.as_ref(), BrandingAssetKind::Logo, |view| {
        output
            .clone()
            .sync_scope(|| asset_response(&conditional, view, "public, max-age=3600"))
            .map_err(Into::into)
    })
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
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

    sqlx::query("UPDATE branding SET updated_at=NULL WHERE id=1")
        .execute(database.seed_db.get_sqlite_connection_pool())
        .await?;
    let request = TestRequest::with_uri("/branding/favicon.ico").to_http_request();
    let verify_empty_favicon = |view: BrandingAssetView<'_>| -> TestResult {
        let response = output
            .clone()
            .sync_scope(|| asset_response(&request, view, "no-cache"))?;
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
        Ok(())
    };
    receive_asset(reader.as_ref(), BrandingAssetKind::Favicon, |view| {
        assert!(view.updated_at.is_none());
        assert!(view.bytes.is_empty());
        assert_eq!(view.mime, "image/x-icon");
        verify_empty_favicon(view)
    })
    .await?;
    DatabaseFixture::worker_fence(&database.db).await?;
    assert_eq!(original.used_bytes(), output_baseline);
    let pressure = occupy_except(&original, 0)?;
    verify_empty_favicon(BrandingAssetView {
        bytes: b"",
        mime: "image/x-icon",
        updated_at: None,
    })?;
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);
    assert_eq!(original.used_bytes(), output_baseline);
    drop(reader);
    response_owner.shutdown().await?;
    database.close().await
}

struct Ready;

impl ApplicationReadiness for Ready {
    fn is_ready(&self) -> bool {
        true
    }
}

/// Real Compress preserves supported image MIME and encodes the public metadata JSON.
/// The small legal title exercises the inline codec path; SQLite still uses real native joins.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_real_compress_pipeline_preserves_body_and_native_owner() -> TestResult {
    let source = vec![0x4f; 8192];
    let database = DatabaseFixture::new(&source, b"icon", None).await?;
    let updated = sqlx::query("UPDATE branding SET app_title=? WHERE id=1")
        .bind("界".repeat(128))
        .execute(database.seed_db.get_sqlite_connection_pool())
        .await?;
    assert_eq!(updated.rows_affected(), 1);
    let owner = web_owner()?;
    let readiness = Shared::try_new(owner.allocation_budget(), || Ready)?
        .map(|ready| ready as &dyn ApplicationReadiness);
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .app_data(Data::new(BrandingReads {
                repository: database.repository.branding_reader(),
                readiness,
            }))
            .configure(configure_public_branding_routes),
    )
    .await;

    let response = test::call_service(
        &app,
        TestRequest::get()
            .uri(BRANDING_LOGO_URL)
            .insert_header((header::ACCEPT_ENCODING, "gzip"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(&test::read_body(response).await[..], source.as_slice());
    drop(database.retain_row().await?);

    for path in [BRANDING_FAVICON_URL, "/favicon.ico"] {
        let response = test::call_service(&app, TestRequest::get().uri(path).to_request()).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .ok_or("favicon MIME missing")?,
            "image/x-icon"
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .ok_or("favicon cache policy missing")?,
            "no-cache"
        );
        assert_eq!(&test::read_body(response).await[..], b"icon");
        drop(database.retain_row().await?);
    }

    let response = test::call_service(
        &app,
        TestRequest::get()
            .uri("/branding.json")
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
    drop(database.retain_row().await?);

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
        serde_json::from_slice::<Value>(&decoded)?,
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
