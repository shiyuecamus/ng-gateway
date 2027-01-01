use super::*;
#[cfg(feature = "ui-embedded")]
use crate::static_ui::snapshot::EmbeddedUi;
use crate::{
    api::{self, public::health},
    static_ui::{
        self,
        response::{self as static_ui_response, PreparedResponse},
    },
    streams::Streams,
    ServerLifecycle, ServerOwner,
};
use ::actix_files::NamedFile;
use ::actix_web::{rt, web, App, HttpResponse, HttpServer};
use ::tempfile::TempDir;
use ::uuid::Uuid;
use actix_web::{
    body::{to_bytes, MessageBody},
    http::{header, Method, StatusCode},
    test,
};
use ng_gateway_compression::EncodingError;
use ng_gateway_domain::{
    lifecycle::{tasks::ProcessTasks, StartupContext},
    ports::branding::BrandingAssetKind,
};
use ng_gateway_models::lifecycle::TaskExit;
use ng_gateway_runtime::{
    admission::ByteBudget, execution::ProcessMemory, supervision::TaskFailure,
};
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
#[cfg(feature = "ui-embedded")]
use std::borrow::Cow;
#[cfg(unix)]
use std::os::unix::fs as unix_fs;
use std::{
    error::Error,
    fs,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    net::TcpListener,
    path::{Path, PathBuf},
    str as std_str,
    sync::mpsc,
};
use test::TestRequest;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    runtime::{Builder, Handle},
    task::{JoinError, JoinHandle},
    time,
};

fn settings(directory: &Path, store: &Path, extra: &str) -> Result<Settings, Box<dyn Error>> {
    let path = directory.join("gateway.toml");
    fs::write(&path,format!("[web.ui]\nenabled=true\nmode='filesystem'\nfilesystem_root={:?}\n[web.ui.limits]\n{extra}\n",store.to_string_lossy()))?;
    Ok(Settings::new(path.to_string_lossy().into_owned())?)
}

struct Fixture {
    _directory: TempDir,
    store: UiArtifactStore,
    source: PathBuf,
    owner: UiPreparation,
    memory: ProcessMemory,
    memory_before_ui: (usize, usize),
}
impl Fixture {
    fn new(payload: &[u8]) -> Result<Self, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("dist");
        fs::create_dir(&source)?;
        fs::write(source.join("index.html"), b"<main>original UI</main>")?;
        fs::write(source.join("asset.bin"), payload)?;
        let root = directory.path().join("ui-store");
        let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
        store.publish(&source)?;
        let memory = ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?;
        let memory_before_ui = memory.usage();
        let owner = UiPreparation::new(
            &settings(directory.path(), &root, "")?,
            &startup()?,
            &memory,
        )?;
        Ok(Self {
            _directory: directory,
            store,
            source,
            owner,
            memory,
            memory_before_ui,
        })
    }
}

#[actix_web::test]
async fn actual_http1_head_keeps_selected_representation_length_and_sends_no_body(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(&[b'a'; 1024])?;
    let service = fixture.owner.prepare().await?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    let server = HttpServer::new(move || {
        App::new()
            .app_data(service.clone())
            .configure(static_ui::configure_ui_routes)
    })
    .workers(1)
    .disable_signals()
    .listen(listener)?
    .run();
    let handle = server.handle();
    let task = rt::spawn(server);
    let observe = |method: &'static str, coding: &'static str| async move {
        let request = format!(
            "{method} /asset.bin HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: {coding}\r\nConnection: close\r\n\r\n"
        );
        let response = time::timeout(Duration::from_secs(3), async {
            let mut connection = TcpStream::connect(address).await?;
            AsyncWriteExt::write_all(&mut connection, request.as_bytes()).await?;
            let mut response = Vec::new();
            AsyncReadExt::read_to_end(&mut connection, &mut response).await?;
            Ok::<_, IoError>(response)
        })
        .await??;
        let end = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .ok_or("HTTP/1.1 response headers missing")?;
        let headers = std_str::from_utf8(&response[..end])?;
        assert!(headers.starts_with("HTTP/1.1 200 "));
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .ok_or("HTTP/1.1 Content-Length missing")?
            .1
            .trim()
            .parse::<usize>()?;
        Ok::<_, Box<dyn Error>>((length, response.len() - end - 4))
    };
    let observations = async {
        let identity = (
            observe("GET", "identity").await?,
            observe("HEAD", "identity").await?,
        );
        let gzip = (
            observe("GET", "gzip").await?,
            observe("HEAD", "gzip").await?,
        );
        Ok::<_, Box<dyn Error>>([identity, gzip])
    }
    .await;
    handle.stop(true).await;
    task.await??;
    fixture.owner.stop().await?;
    for ((get_length, get_body_bytes), (head_length, head_body_bytes)) in observations? {
        assert!(get_body_bytes > 0);
        assert_eq!(get_length, get_body_bytes);
        assert_eq!(head_length, get_length);
        assert_eq!(head_body_bytes, 0);
    }
    Ok(())
}

#[tokio::test]
async fn original_fs_snapshot_survives_pointer_change_and_range_keeps_full_payload_credit(
) -> Result<(), Box<dyn Error>> {
    let payload = vec![b'x'; 1024 * 1024];
    let fixture = Fixture::new(&payload)?;
    let budget = fixture.owner.control.budget.clone();
    let baseline = budget.used_bytes();
    let service = fixture.owner.prepare().await?;
    let original = fixture.store.current()?.ok_or("source missing")?.id;
    assert_eq!(service.index.tree, original);
    fs::write(fixture.source.join("asset.bin"), b"new generation bytes")?;
    let next = fixture.store.publish(&fixture.source)?;
    assert_ne!(next.id, original);
    fs::remove_file(fixture.source.join("asset.bin"))?;
    let request = TestRequest::get()
        .uri("/asset.bin")
        .insert_header((header::RANGE, "bytes=7-10"))
        .to_http_request();
    let mut response = static_ui_response::serve(&request, &service);
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    // The generic to_bytes collector copies. Take the actual immutable chunk,
    // and retire response-head holders so this assertion isolates body ownership.
    response.headers_mut().clear();
    let bytes = response
        .into_body()
        .try_into_bytes()
        .map_err(|_| "expected direct immutable body")?;
    assert_eq!(&bytes[..], b"xxxx");
    let same = fixture.owner.prepare().await?;
    assert_eq!(same.index.tree, original);
    drop(same);
    drop(service);
    fixture.owner.stop().await?;
    assert!(
        budget.used_bytes() >= baseline + payload.len(),
        "a four-byte visible slice released its original backing credit"
    );
    drop(bytes);
    assert_eq!(budget.used_bytes(), baseline);
    drop(fixture.owner);
    assert_eq!(budget.used_bytes(), 0);
    drop(budget);
    assert_eq!(fixture.memory.usage(), fixture.memory_before_ui);
    Ok(())
}

#[tokio::test]
async fn corrupted_declared_payload_is_never_published_and_failure_stays_typed(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let current = fixture.store.current()?.ok_or("source missing")?;
    fs::write(current.directory.join("asset.bin"), b"different")?;
    let first = fixture
        .owner
        .prepare()
        .await
        .err()
        .ok_or("corrupt snapshot published")?;
    assert!(matches!(first.cause, UiError::Content { .. }));
    let second = fixture
        .owner
        .prepare()
        .await
        .err()
        .ok_or("failed owner became ready")?;
    assert!(Arc::ptr_eq(&first, &second));
    let stopped = fixture
        .owner
        .stop()
        .await
        .err()
        .ok_or("failure became green on stop")?;
    assert!(Arc::ptr_eq(&first, &stopped));
    Ok(())
}

#[tokio::test]
async fn missing_store_or_manifest_has_no_raw_directory_fallback() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let raw = directory.path().join("raw-dist");
    fs::create_dir(&raw)?;
    fs::write(raw.join("index.html"), b"raw is not a sealed UI")?;
    let owner = UiPreparation::new(
        &settings(directory.path(), &raw, "")?,
        &startup()?,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let failure = owner.prepare().await.err().ok_or("raw fallback accepted")?;
    assert!(matches!(
        failure.cause,
        UiError::Io { .. } | UiError::Invalid(_)
    ));
    let fixture = Fixture::new(b"expected")?;
    let id = fixture.store.current()?.ok_or("source missing")?.id;
    let root = fixture._directory.path().join("ui-store");
    fs::remove_file(root.join("manifests").join(format!("{id}.jsonl")))?;
    let failure = fixture
        .owner
        .prepare()
        .await
        .err()
        .ok_or("missing manifest accepted")?;
    assert!(matches!(failure.cause, UiError::Io { .. }));
    Ok(())
}

#[tokio::test]
async fn dropped_prepare_and_cancelled_stop_retain_real_worker_until_exit(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let owner = &fixture.owner;
    let budget = owner.control.budget.clone();
    let baseline = budget.used_bytes();
    let (release, wait) = mpsc::sync_channel::<()>(1);
    let control = Arc::clone(&owner.control);
    let deadline = Instant::now() + Duration::from_secs(2);
    let worker = owner.begin(deadline, move || {
        wait.recv()
            .map_err(|_| control.failure(UiError::Invalid("fixture release channel")))?;
        Err(control.failure(UiError::Cancelled))
    })?;
    *owner.state.lock().await = State::Working(worker);
    assert!(time::timeout(Duration::from_millis(10), owner.prepare())
        .await
        .is_err());
    assert!(budget.used_bytes() >= baseline + owner.control.limits().native_worker_bytes);
    assert!(time::timeout(Duration::from_millis(10), owner.stop())
        .await
        .is_err());
    assert!(budget.used_bytes() >= baseline + owner.control.limits().native_worker_bytes);
    {
        let state = owner.state.lock().await;
        let State::Working(worker) = &*state else {
            return Err("held worker was detached".into());
        };
        assert_eq!(worker.deadline, deadline);
    }
    release.send(())?;
    let failure = time::timeout(Duration::from_secs(2), owner.stop())
        .await?
        .err()
        .ok_or("dropped waiter became green")?;
    assert!(matches!(failure.cause, UiError::WaiterDropped));
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn original_deadline_failure_is_retained_after_late_worker_exit() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(b"expected")?;
    let owner = &fixture.owner;
    let budget = owner.control.budget.clone();
    let baseline = budget.used_bytes();
    let (release, wait) = mpsc::sync_channel::<()>(1);
    let control = Arc::clone(&owner.control);
    let deadline = Instant::now() + Duration::from_millis(10);
    let worker = owner.begin(deadline, move || {
        let _ = wait.recv();
        Err(control.failure(UiError::Cancelled))
    })?;
    *owner.state.lock().await = State::Working(worker);
    let first = owner
        .prepare()
        .await
        .err()
        .ok_or("expired worker became ready")?;
    assert!(matches!(first.cause, UiError::Deadline));
    assert!(budget.used_bytes() >= baseline + owner.control.limits().native_worker_bytes);
    release.send(())?;
    let stopped = owner
        .stop()
        .await
        .err()
        .ok_or("deadline failure became green")?;
    assert!(Arc::ptr_eq(&first, &stopped));
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn quota_refusal_precedes_worker_creation_and_new_owner_can_recover(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("dist");
    fs::create_dir(&source)?;
    fs::write(source.join("index.html"), b"real public UI")?;
    let root = directory.path().join("ui-store");
    UiArtifactStore::new(root.clone(), UiBuildLimits::default())?.publish(&source)?;
    let limited = UiPreparation::new(
        &settings(directory.path(), &root, "max_retained_bytes=1048576")?,
        &startup()?,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let budget = limited.control.budget.clone();
    let baseline = budget.used_bytes();
    let failure = limited
        .prepare()
        .await
        .err()
        .ok_or("native reservation exceeded quota")?;
    assert!(matches!(failure.cause, UiError::Capacity(_)));
    assert_eq!(budget.used_bytes(), baseline);
    let recovered = UiPreparation::new(
        &settings(directory.path(), &root, "")?,
        &startup()?,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let service = recovered.prepare().await?;
    assert!(service.index.files.contains_key(b"index.html".as_slice()));
    drop(service);
    recovered.stop().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn declared_symlink_replacement_and_unlisted_private_files_never_escape(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let artifact = fixture.store.current()?.ok_or("source missing")?;
    let outside = fixture._directory.path().join("outside");
    fs::write(&outside, b"outside fixture")?;
    fs::remove_file(artifact.directory.join("asset.bin"))?;
    unix_fs::symlink(&outside, artifact.directory.join("asset.bin"))?;
    assert!(fixture.owner.prepare().await.is_err());
    let fixture = Fixture::new(b"expected")?;
    let artifact = fixture.store.current()?.ok_or("source missing")?;
    fs::write(
        artifact.directory.join("private.env"),
        b"not declared in public manifest",
    )?;
    let service = fixture.owner.prepare().await?;
    assert!(!service.index.files.contains_key(b"private.env".as_slice()));
    let request = TestRequest::get().uri("/private.env").to_http_request();
    assert_eq!(
        static_ui_response::serve(&request, &service).status(),
        StatusCode::NOT_FOUND
    );
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn rfc_preconditions_run_before_range_and_etags_supersede_dates() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(b"0123456789abcdefghij")?;
    let service = fixture.owner.prepare().await?;
    let asset = service
        .index
        .files
        .get(b"asset.bin".as_slice())
        .ok_or("asset missing")?;
    let tag = asset.identity.etag.to_str()?.to_owned();
    let weak = format!("W/{tag}");
    let modified = asset
        .modified_header
        .as_ref()
        .ok_or("same-fd time missing")?
        .to_str()?
        .to_owned();
    let earlier = "Thu, 01 Jan 1970 00:00:00 GMT".to_owned();
    let later = "Fri, 01 Jan 2100 00:00:00 GMT".to_owned();
    let cases = vec![
        (
            vec![
                (header::IF_MATCH, "*".to_owned()),
                (header::IF_UNMODIFIED_SINCE, earlier.clone()),
            ],
            StatusCode::OK,
        ),
        (
            vec![
                (header::IF_MATCH, "\"different\"".to_owned()),
                (header::RANGE, "bytes=invalid".to_owned()),
            ],
            StatusCode::PRECONDITION_FAILED,
        ),
        (
            vec![
                (header::IF_NONE_MATCH, tag.clone()),
                (header::RANGE, "bytes=invalid".to_owned()),
            ],
            StatusCode::NOT_MODIFIED,
        ),
        (
            vec![
                (header::IF_NONE_MATCH, "\"different\"".to_owned()),
                (header::IF_MODIFIED_SINCE, later),
            ],
            StatusCode::OK,
        ),
        (
            vec![(header::IF_MATCH, weak.clone())],
            StatusCode::PRECONDITION_FAILED,
        ),
        (
            vec![(header::IF_NONE_MATCH, weak.clone())],
            StatusCode::NOT_MODIFIED,
        ),
        (
            vec![(header::IF_UNMODIFIED_SINCE, earlier.clone())],
            StatusCode::PRECONDITION_FAILED,
        ),
        (
            vec![(header::IF_MODIFIED_SINCE, modified.clone())],
            StatusCode::NOT_MODIFIED,
        ),
        (
            vec![(header::IF_UNMODIFIED_SINCE, "invalid-date".to_owned())],
            StatusCode::OK,
        ),
        (
            vec![
                (header::IF_RANGE, tag),
                (header::RANGE, "bytes=0-1".to_owned()),
            ],
            StatusCode::PARTIAL_CONTENT,
        ),
        (
            vec![
                (header::IF_RANGE, weak),
                (header::RANGE, "bytes=0-1".to_owned()),
            ],
            StatusCode::OK,
        ),
        (
            vec![
                (header::IF_RANGE, modified),
                (header::RANGE, "bytes=0-1".to_owned()),
            ],
            // Last-Modified has no demonstrated strong uniqueness guarantee.
            StatusCode::OK,
        ),
        (
            vec![
                (header::IF_RANGE, earlier),
                (header::RANGE, "bytes=0-1".to_owned()),
            ],
            StatusCode::OK,
        ),
    ];
    for (headers, status) in cases {
        let mut request = TestRequest::get().uri("/asset.bin");
        for pair in headers {
            request = request.insert_header(pair);
        }
        let response = static_ui_response::serve(&request.to_http_request(), &service);
        assert_eq!(response.status(), status);
        if status == StatusCode::NOT_MODIFIED || status == StatusCode::PRECONDITION_FAILED {
            assert!(to_bytes(response.into_body()).await?.is_empty());
        }
    }
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn ranges_head_and_multipart_keep_checked_exact_lengths() -> Result<(), Box<dyn Error>> {
    let payload = b"0123456789abcdefghij";
    let fixture = Fixture::new(payload)?;
    let service = fixture.owner.prepare().await?;
    for (range, expected) in [
        ("bytes=0-0", b"0".as_slice()),
        ("bytes=-3", b"hij".as_slice()),
        ("bytes=15-99999", b"fghij".as_slice()),
        ("bytes=0-1,2-4,3-5", b"012345".as_slice()),
    ] {
        let request = TestRequest::get()
            .uri("/asset.bin")
            .insert_header((header::RANGE, range))
            .to_http_request();
        let response = static_ui_response::serve(&request, &service);
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(&to_bytes(response.into_body()).await?[..], expected);
    }
    for range in ["bytes=999-1000", "bytes=-0", "bytes=bad"] {
        let request = TestRequest::get()
            .uri("/asset.bin")
            .insert_header((header::RANGE, range))
            .to_http_request();
        let response = static_ui_response::serve(&request, &service);
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .ok_or("unsatisfied range metadata missing")?,
            "bytes */20"
        );
    }
    let request = TestRequest::default()
        .method(Method::HEAD)
        .uri("/asset.bin")
        .insert_header((header::RANGE, "bytes=not-valid"))
        .to_http_request();
    let response = static_ui_response::serve(&request, &service);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .ok_or("HEAD length missing")?,
        "20"
    );
    assert!(to_bytes(response.into_body()).await?.is_empty());
    let request = TestRequest::get()
        .uri("/asset.bin")
        .insert_header((header::RANGE, "bytes=0-1,10-11"))
        .to_http_request();
    let response = static_ui_response::serve(&request, &service);
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let kind = response
        .headers()
        .get(header::CONTENT_TYPE)
        .ok_or("multipart type missing")?
        .to_str()?
        .to_owned();
    let delimiter = kind
        .strip_prefix("multipart/byteranges; boundary=")
        .ok_or("bad multipart type")?;
    let length = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .ok_or("multipart length missing")?
        .to_str()?
        .parse::<usize>()?;
    let bytes = to_bytes(response.into_body()).await?;
    assert_eq!(bytes.len(), length);
    let expected=format!("--{delimiter}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-1/20\r\n\r\n01\r\n--{delimiter}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 10-11/20\r\n\r\nab\r\n--{delimiter}--\r\n");
    assert_eq!(&bytes[..], expected.as_bytes());
    drop(service);
    fixture.owner.stop().await?;
    let empty = Fixture::new(&[])?;
    let service = empty.owner.prepare().await?;
    let request = TestRequest::get()
        .uri("/asset.bin")
        .insert_header((header::RANGE, "bytes=0-0"))
        .to_http_request();
    assert_eq!(
        static_ui_response::serve(&request, &service).status(),
        StatusCode::RANGE_NOT_SATISFIABLE
    );
    drop(service);
    empty.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn route_prefix_paths_and_spa_fallback_do_not_expose_unclaimed_api_or_assets(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"payload")?;
    let service = fixture.owner.prepare().await?;
    for (path, status) in [
        ("/", 200),
        ("/dashboard/devices", 200),
        ("/apix/devices", 200),
        ("/api/unknown", 404),
        ("/%61pi/unknown", 404),
        ("/health", 404),
        ("/health/live", 404),
        ("/health/ready", 404),
        ("/metrics", 404),
        ("/missing.js", 404),
        ("/asset/%2e%2e/private", 400),
        ("/asset%5cprivate", 400),
        ("/%00", 400),
        ("/%ff", 400),
    ] {
        let request = TestRequest::get().uri(path).to_http_request();
        assert_eq!(
            static_ui_response::serve(&request, &service)
                .status()
                .as_u16(),
            status,
            "{path}"
        );
    }
    let request = TestRequest::post().uri("/dashboard").to_http_request();
    assert_eq!(
        static_ui_response::serve(&request, &service).status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn response_quota_recovers_and_last_header_alias_retires_real_data(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"payload")?;
    let service = fixture.owner.prepare().await?;
    let budget = service.control.budget.clone();
    let occupancy = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining occupancy denied")?;
    let request = TestRequest::get().uri("/asset.bin").to_http_request();
    assert_eq!(
        static_ui_response::serve(&request, &service).status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(occupancy);
    let response = static_ui_response::serve(&request, &service);
    assert_eq!(response.status(), StatusCode::OK);
    let last = response
        .headers()
        .get(header::ETAG)
        .ok_or("entity tag missing")?
        .clone();
    drop(response);
    drop(service);
    fixture.owner.stop().await?;
    let retained = budget.used_bytes();
    let another = last.clone();
    drop(last);
    assert_eq!(budget.used_bytes(), retained);
    drop(another);
    assert!(budget.used_bytes() < retained);
    let after_last_alias = budget.used_bytes();
    let reused = HttpResponse::Ok().finish();
    assert_eq!(budget.used_bytes(), after_last_alias);
    drop(reused);
    Ok(())
}

#[tokio::test]
async fn unconfigured_branding_reads_the_admitted_snapshot_including_revalidation(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"test")?;
    fs::create_dir(fixture.source.join("static"))?;
    fs::write(fixture.source.join("static/logo.png"), b"original logo")?;
    fs::write(fixture.source.join("favicon.ico"), b"original favicon")?;
    fixture.store.publish(&fixture.source)?;
    let service = fixture.owner.prepare().await?;
    fs::write(fixture.source.join("static/logo.png"), b"unverified logo")?;
    for (kind, route, expected) in [
        (BrandingAssetKind::Logo, "/branding/logo", "original logo"),
        (
            BrandingAssetKind::Favicon,
            "/branding/favicon.ico",
            "original favicon",
        ),
        (
            BrandingAssetKind::Favicon,
            "/favicon.ico",
            "original favicon",
        ),
    ] {
        let req = TestRequest::get().uri(route).to_http_request();
        let response = service
            .default_branding(&req, kind)
            .ok_or("missing bundled image")?;
        let tag = response
            .headers()
            .get(header::ETAG)
            .ok_or("missing ETag")?
            .clone();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            &to_bytes(response.into_body()).await?[..],
            expected.as_bytes()
        );
        let cached = TestRequest::get()
            .uri(route)
            .insert_header((header::IF_NONE_MATCH, tag))
            .to_http_request();
        assert_eq!(
            service
                .default_branding(&cached, kind)
                .ok_or("missing image")?
                .status(),
            StatusCode::NOT_MODIFIED
        );
    }
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn navigation_and_revalidation_restrict_the_console_to_local_assets(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"offline")?;
    let service = fixture.owner.prepare().await?;
    let initial = TestRequest::get().uri("/").to_http_request();
    let page = static_ui_response::serve(&initial, &service);
    let tag = page
        .headers()
        .get(header::ETAG)
        .ok_or("missing entity tag")?;
    for (request, expected) in [
        (initial, StatusCode::OK),
        (
            TestRequest::default()
                .method(Method::HEAD)
                .uri("/index.html")
                .to_http_request(),
            StatusCode::OK,
        ),
        (
            TestRequest::get()
                .uri("/system/user")
                .insert_header((header::ACCEPT_ENCODING, "br"))
                .to_http_request(),
            StatusCode::OK,
        ),
        (
            TestRequest::get()
                .uri("/")
                .insert_header((header::IF_NONE_MATCH, tag.clone()))
                .to_http_request(),
            StatusCode::NOT_MODIFIED,
        ),
    ] {
        let response = static_ui_response::serve(&request, &service);
        assert_eq!(response.status(), expected);
        let headers = response.headers();
        assert_eq!(
            headers.get("x-dns-prefetch-control").ok_or("DNS policy")?,
            "off"
        );
        assert_eq!(
            headers.get("referrer-policy").ok_or("referrer policy")?,
            "no-referrer"
        );
        let policy = headers
            .get("content-security-policy")
            .ok_or("missing CSP")?
            .to_str()?;
        for source in [
            "default-src 'none'",
            "script-src 'self'",
            "connect-src 'self'",
            "img-src 'self' data: blob:",
            "font-src 'self' data:",
            "manifest-src 'self'",
            "frame-src 'none'",
            "form-action 'self'",
        ] {
            assert!(policy.split(';').any(|s| s.trim() == source), "{source}");
        }
    }
    drop(page);
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn common_identity_ranges_match_independent_actix_files_reference(
) -> Result<(), Box<dyn Error>> {
    let bytes = b"0123456789abcdefghij";
    let fixture = Fixture::new(bytes)?;
    let service = fixture.owner.prepare().await?;
    let artifact = fixture.store.current()?.ok_or("source missing")?;
    for range in [
        None,
        Some("bytes=0-0"),
        Some("bytes=4-"),
        Some("bytes=-3"),
        Some("bytes=999-1000"),
    ] {
        let mut request = TestRequest::get().uri("/asset.bin");
        if let Some(value) = range {
            request = request.insert_header((header::RANGE, value));
        }
        let request = request.to_http_request();
        let ours = static_ui_response::serve(&request, &service);
        let reference =
            NamedFile::open(artifact.directory.join("asset.bin"))?.into_response(&request);
        assert_eq!(ours.status(), reference.status());
        assert_eq!(
            ours.headers().get(header::CONTENT_RANGE),
            reference.headers().get(header::CONTENT_RANGE)
        );
        assert_eq!(
            &to_bytes(ours.into_body()).await?[..],
            &to_bytes(reference.into_body()).await?[..]
        );
    }
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn fallible_native_creation_preserves_io_cause_and_retires_reserved_slot(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let budget = fixture.owner.control.budget.clone();
    let baseline = budget.used_bytes();
    let deadline = fixture.owner.control.startup_deadline;
    let admission = NativeSupervisor::admit(
        &fixture.owner.control,
        Layout::new::<(Arc<UiControl>, Instant)>(),
    )?;
    assert!(budget.used_bytes() > baseline);
    let refusal = IoError::new(StdErrorKind::WouldBlock, "native thread unavailable");
    let result = admission.start(deadline, Err(refusal));
    assert_eq!(budget.used_bytes(), baseline);
    *fixture.owner.state.lock().await = State::from(result);
    let error = fixture
        .owner
        .prepare()
        .await
        .err()
        .ok_or("creation failure was not retained")?;
    assert!(matches!(
        &error.cause,
        UiError::Io { operation: "create native preparation worker", source }
            if source.kind() == StdErrorKind::WouldBlock && source.to_string() == "native thread unavailable"
    ));
    assert_eq!(budget.used_bytes(), baseline);
    let repeated = fixture
        .owner
        .stop()
        .await
        .err()
        .ok_or("native failure became green")?;
    assert!(Arc::ptr_eq(&error, &repeated));
    Ok(())
}

#[tokio::test]
async fn late_native_io_failure_keeps_original_deadline_and_original_io_cause(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let owner = &fixture.owner;
    let (release, wait) = mpsc::sync_channel::<()>(1);
    let control = Arc::clone(&owner.control);
    let deadline = Instant::now() + Duration::from_millis(10);
    let worker = owner.begin(deadline, move || {
        let _ = wait.recv();
        Err(control.failure(UiError::Io {
            operation: "fixture late read",
            source: IoError::new(StdErrorKind::PermissionDenied, "native read denied"),
        }))
    })?;
    *owner.state.lock().await = State::Working(worker);
    let first = owner.prepare().await.err().ok_or("deadline ignored")?;
    assert!(matches!(first.cause, UiError::Deadline));
    release.send(())?;
    let retired = owner.stop().await.err().ok_or("late native failure lost")?;
    let UiError::Retirement {
        primary,
        retirement,
    } = &retired.cause
    else {
        return Err("missing typed composite cause".into());
    };
    assert!(Arc::ptr_eq(primary, &first));
    assert!(
        matches!(&retirement.cause,UiError::Io{source,..} if source.kind()==StdErrorKind::PermissionDenied && source.to_string()=="native read denied")
    );
    let again = owner
        .stop()
        .await
        .err()
        .ok_or("retirement failure became green")?;
    assert!(Arc::ptr_eq(&retired, &again));
    Ok(())
}

#[tokio::test]
async fn dropped_entire_owner_keeps_native_and_supervisor_credit_until_physical_join(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let Fixture {
        owner,
        _directory,
        store,
        source,
        memory,
        memory_before_ui,
    } = fixture;
    let budget = owner.control.budget.clone();
    let required = owner.control.limits().native_worker_bytes;
    let control = Arc::clone(&owner.control);
    let (release, wait) = mpsc::sync_channel::<()>(1);
    let worker = owner.begin(Instant::now() + Duration::from_secs(2), move || {
        let _ = wait.recv();
        Err(control.failure(UiError::Cancelled))
    })?;
    *owner.state.lock().await = State::Working(worker);
    let blocked = budget.used_bytes();
    assert!(blocked > required);
    drop(owner);
    assert_eq!(
        budget.used_bytes(),
        blocked,
        "dropping the waiter/owner released a still blocked native worker"
    );
    release.send(())?;
    time::timeout(Duration::from_secs(2), async {
        while budget.used_bytes() != 0 {
            time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    drop(budget);
    assert_eq!(memory.usage(), memory_before_ui);
    drop((_directory, store, source));
    Ok(())
}

#[cfg(feature = "ui-embedded")]
#[tokio::test]
async fn compiled_embedded_tree_uses_image_backing_and_enforces_original_content_limits(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("gateway.toml");
    fs::write(&file, "[web.ui]\nenabled=true\nmode='embedded'\n")?;
    let settings = Settings::new(file.to_string_lossy().into_owned())?;
    let owner = UiPreparation::new(
        &settings,
        &startup()?,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let budget = owner.control.budget.clone();
    let baseline = budget.used_bytes();
    let service = owner.prepare().await?;
    assert_eq!(service.index.tree, env!("NG_EMBEDDED_UI_TREE").parse()?);
    let mut identity_bytes = 0;
    let mut encoded_bytes = 0;
    for (name, asset) in &service.index.files {
        let path = std_str::from_utf8(name)?;
        let image =
            EmbeddedUi::get(path).ok_or("served asset is missing from the compiled image")?;
        let Cow::Borrowed(bytes) = image.data else {
            return Err("compiled asset has dynamic backing".into());
        };
        assert_eq!(asset.identity.body.len(), bytes.len(), "{path}");
        if !bytes.is_empty() {
            assert_eq!(asset.identity.body.as_ptr(), bytes.as_ptr(), "{path}");
        }
        assert!(asset.modified.is_none());
        assert!(asset.modified_header.is_none());
        identity_bytes += bytes.len();
        encoded_bytes += asset
            .coded
            .iter()
            .map(|coded| coded.body.len())
            .sum::<usize>();
    }
    assert!(
        budget.used_bytes() < baseline + encoded_bytes + identity_bytes / 2,
        "fixed image was charged as dynamically released payload heap"
    );
    let request = TestRequest::get().uri("/index.html").to_http_request();
    let mut response = static_ui_response::serve(&request, &service);
    assert!(response.headers().get(header::LAST_MODIFIED).is_none());
    response.headers_mut().clear();
    drop(response);
    drop(service);
    owner.stop().await?;
    fs::write(&file,"[web.ui]\nenabled=true\nmode='embedded'\n[web.ui.limits]\nmax_asset_bytes=16\nmax_content_bytes=16\n")?;
    let denied = UiPreparation::new(
        &Settings::new(file.to_string_lossy().into_owned())?,
        &startup()?,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let error = denied
        .prepare()
        .await
        .err()
        .ok_or("image content limit was ignored")?;
    assert!(matches!(
        error.cause,
        UiError::Capacity("embedded asset bytes") | UiError::Capacity("embedded content bytes")
    ));
    Ok(())
}

#[actix_web::test]
async fn actual_listener_retires_before_held_ui_and_cancelled_web_drain_resumes(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"original UI")?;
    let owner = &fixture.owner;
    let budget = owner.control.budget.clone();
    let baseline = budget.used_bytes();
    let (release, wait) = mpsc::sync_channel::<()>(1);
    let control = Arc::clone(&owner.control);
    let deadline = Instant::now() + Duration::from_secs(2);
    let worker = owner.begin(deadline, move || {
        wait.recv()
            .map_err(|_| control.failure(UiError::Invalid("listener fixture release")))?;
        Err(control.failure(UiError::Cancelled))
    })?;
    *owner.state.lock().await = State::Working(worker);
    let streams = Streams::new(
        owner.control.settings.web.authentication.clone(),
        Duration::from_millis(owner.control.settings.general.shutdown_timeout_ms),
    )?;
    let socket = TcpListener::bind(("127.0.0.1", 0))?;
    socket.set_nonblocking(true)?;
    let address = socket.local_addr()?;
    let server = HttpServer::new(|| {
        App::new().default_service(web::to(|| async {
            HttpResponse::Ok().body("actual listener is active")
        }))
    })
    .workers(1)
    .disable_signals()
    .listen(socket)?
    .run();
    let cancellation = startup()?.cancellation;
    let ListenerSupervisor { tasks, driver } =
        supervise_listener(Handle::current(), cancellation.clone())?;
    let mut lifecycle = ServerLifecycle::Running(ServerOwner::new(server, cancellation, &tasks)?);
    let mut connection =
        time::timeout(Duration::from_secs(1), TcpStream::connect(address)).await??;
    AsyncWriteExt::write_all(
        &mut connection,
        b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await?;
    let mut response = String::new();
    time::timeout(
        Duration::from_secs(1),
        AsyncReadExt::read_to_string(&mut connection, &mut response),
    )
    .await??;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("actual listener is active"));
    assert!(time::timeout(
        Duration::from_millis(30),
        lifecycle.drain(Some(owner), None, &streams),
    )
    .await
    .is_err());
    // The cancelled drain cannot release the held worker's count/backing, but
    // listener shutdown must already have reached the actual network boundary.
    assert!(budget.used_bytes() >= baseline + owner.control.limits().native_worker_bytes);
    time::timeout(Duration::from_secs(1), async {
        loop {
            match TcpStream::connect(address).await {
                Err(error) if error.kind() == StdErrorKind::ConnectionRefused => break,
                Err(error) => return Err(error),
                Ok(connection) => drop(connection),
            }
            time::sleep(Duration::from_millis(2)).await;
        }
        Ok::<(), IoError>(())
    })
    .await??;
    assert!(streams.cancel.is_cancelled());
    {
        let state = owner.state.lock().await;
        let State::Working(worker) = &*state else {
            return Err("real native worker was discarded during Web drain".into());
        };
        assert_eq!(worker.deadline, deadline);
        assert!(!worker.task.is_finished());
    }
    release.send(())?;
    time::timeout(
        Duration::from_secs(2),
        lifecycle.drain(Some(owner), None, &streams),
    )
    .await??;
    assert!(matches!(
        lifecycle,
        ServerLifecycle::Stopped { failure: None }
    ));
    assert_eq!(budget.used_bytes(), baseline);
    lifecycle.drain(Some(owner), None, &streams).await?;
    assert_eq!(budget.used_bytes(), baseline);
    tasks.registry.close();
    driver.await??;
    Ok(())
}

#[tokio::test]
async fn five_prepared_representations_negotiate_quality_wildcards_and_distinct_validators(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(&b"x".repeat(65536))?;
    let service = fixture.owner.prepare().await?;
    let asset = service
        .index
        .files
        .get(b"asset.bin".as_slice())
        .ok_or("asset missing")?;
    let identity_tag = asset.identity.etag.clone();
    for (accepted, status, coding) in [
        ("br", 200, "br"),
        ("gzip", 200, "gzip"),
        ("deflate", 200, "deflate"),
        ("zstd", 200, "zstd"),
        ("gzip;q=0.4,identity;q=0.8", 200, "identity"),
        ("br;q=0.5,gzip;q=0.9", 200, "gzip"),
        ("identity;q=0,*;q=1", 200, "br"),
        ("gzip;q=0,*;q=1,identity;q=0", 200, "br"),
        ("*;q=0,gzip;q=1", 200, "gzip"),
        ("GZIP,identity;q=0", 200, "gzip"),
        ("unknown,identity;q=0", 406, ""),
        ("*;q=0", 406, ""),
        ("gzip;q=2", 400, ""),
        ("gzip;q=0,gzip;q=1", 400, ""),
        ("gzip;q=0.1;q=0.2", 400, ""),
        ("gzip;q=0.0005", 400, ""),
        ("gzip;foo=bar", 400, ""),
        ("gzip;q=NaN", 400, ""),
        ("", 200, "identity"),
        (", , ", 200, "identity"),
        ("gzip;q=0.4,,br;q=0.8", 200, "br"),
    ] {
        let request = TestRequest::get()
            .uri("/asset.bin")
            .insert_header((header::ACCEPT_ENCODING, accepted))
            .to_http_request();
        let response = static_ui_response::serve(&request, &service);
        assert_eq!(response.status().as_u16(), status, "{accepted}");
        assert_eq!(
            response.headers().get(header::VARY).ok_or("Vary missing")?,
            "Accept-Encoding, Range"
        );
        if status != 200 {
            continue;
        }
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .ok_or("coding missing")?,
            coding
        );
        if coding != "identity" {
            assert_ne!(
                response.headers().get(header::ETAG).ok_or("ETag missing")?,
                &identity_tag
            );
        }
        let representation = if coding == "identity" {
            &asset.identity
        } else {
            asset
                .coded
                .iter()
                .find(|r| r.encoding.as_str() == coding)
                .ok_or("prepared coding missing")?
        };
        assert_eq!(to_bytes(response.into_body()).await?, representation.body);
    }
    let gzip = &asset.coded[2];
    for (condition, value, status) in [
        (header::IF_NONE_MATCH, gzip.etag.clone(), 304),
        (header::IF_NONE_MATCH, identity_tag.clone(), 200),
        (header::IF_MATCH, identity_tag, 412),
    ] {
        let request = TestRequest::get()
            .uri("/asset.bin")
            .insert_header((header::ACCEPT_ENCODING, "gzip,identity;q=0"))
            .insert_header((condition, value))
            .to_http_request();
        assert_eq!(
            static_ui_response::serve(&request, &service)
                .status()
                .as_u16(),
            status
        );
    }
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn coded_head_and_identity_forbidden_ranges_never_encode_a_multipart_container(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(&b"x".repeat(65536))?;
    let service = fixture.owner.prepare().await?;
    let asset = service
        .index
        .files
        .get(b"asset.bin".as_slice())
        .ok_or("asset missing")?;
    for (method, accepted, range, coding, status) in [
        (Method::GET, "gzip", "bytes=0-7", "identity", 206),
        (Method::GET, "gzip,identity;q=0", "bytes=0-7", "gzip", 200),
        (Method::GET, "br,identity;q=0", "bytes=0-1,8-9", "br", 200),
        (Method::HEAD, "gzip", "bytes=0-1,8-9", "gzip", 200),
    ] {
        let request = TestRequest::default()
            .method(method.clone())
            .uri("/asset.bin")
            .insert_header((header::ACCEPT_ENCODING, accepted))
            .insert_header((header::RANGE, range))
            .to_http_request();
        let response = static_ui_response::serve(&request, &service);
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .ok_or("coding missing")?,
            coding
        );
        if method == Method::HEAD {
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .ok_or("HEAD length missing")?
                    .to_str()?
                    .parse::<usize>()?,
                asset.coded[2].body.len()
            );
            assert!(to_bytes(response.into_body()).await?.is_empty());
        } else if coding != "identity" {
            assert!(!response
                .headers()
                .get(header::CONTENT_TYPE)
                .ok_or("content type missing")?
                .to_str()?
                .starts_with("multipart/"));
            let expected = asset
                .coded
                .iter()
                .find(|r| r.encoding.as_str() == coding)
                .ok_or("coding missing")?;
            assert_eq!(to_bytes(response.into_body()).await?, expected.body);
        }
    }
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[actix_web::test]
async fn actual_ui_route_reaches_wildcard_selection_without_global_compress_rejection(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(&b"x".repeat(65536))?;
    let service = fixture.owner.prepare().await?;
    let app = test::init_service(
        App::new()
            .app_data(service.clone())
            .configure(health::configure)
            .configure(api::configure_public_routes)
            .configure(static_ui::configure_ui_routes),
    )
    .await;
    let request = TestRequest::get()
        .uri("/asset.bin")
        .insert_header((header::ACCEPT_ENCODING, "identity;q=0,*;q=1"))
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_ENCODING)
            .ok_or("coding missing")?,
        "br"
    );
    let expected = service
        .index
        .files
        .get(b"asset.bin".as_slice())
        .ok_or("asset missing")?
        .coded[0]
        .body
        .clone();
    assert_eq!(test::read_body(response).await, expected);
    let health =
        test::call_service(&app, TestRequest::get().uri("/health/ready").to_request()).await;
    assert_eq!(health.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(app);
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn coded_slice_retains_full_backing_and_coding_quota_refusal_can_recover(
) -> Result<(), Box<dyn Error>> {
    let payload: Vec<u8> = (0..262144)
        .map(|n| ((n * 31 + n / 257) % 256) as u8)
        .collect();
    let fixture = Fixture::new(&payload)?;
    let baseline = fixture.owner.control.budget.used_bytes();
    let service = fixture.owner.prepare().await?;
    let asset = service
        .index
        .files
        .get(b"asset.bin".as_slice())
        .ok_or("asset missing")?;
    let length = asset.coded[2].body.len();
    let slice = asset.coded[2].body.slice(..4);
    drop(service);
    fixture.owner.stop().await?;
    assert!(fixture.owner.control.budget.used_bytes() >= baseline + length);
    drop(slice);
    assert_eq!(fixture.owner.control.budget.used_bytes(), baseline);

    let fixture = Fixture::new(&b"x".repeat(1024 * 1024))?;
    let root = fixture._directory.path().join("ui-store");
    let owner = UiPreparation::new(
        &settings(
            fixture._directory.path(),
            &root,
            "max_retained_bytes=8388608",
        )?,
        &startup()?,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let baseline = owner.control.budget.used_bytes();
    let failure = owner
        .prepare()
        .await
        .err()
        .ok_or("codec workspace exceeded aggregate quota")?;
    assert!(matches!(
        failure.cause,
        UiError::Compression(EncodingError::Quota("codec workspace"))
    ));
    assert_eq!(owner.control.budget.used_bytes(), baseline);
    let recovered = UiPreparation::new(
        &settings(fixture._directory.path(), &root, "")?,
        &startup()?,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let ready = recovered.prepare().await?;
    assert_eq!(
        ready
            .index
            .files
            .get(b"asset.bin".as_slice())
            .ok_or("asset missing")?
            .coded
            .len(),
        4
    );
    drop(ready);
    recovered.stop().await?;
    Ok(())
}

#[tokio::test]
async fn original_http_deadline_fences_body_and_conditional_results() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new(b"fenced public body")?;
    let service = fixture.owner.prepare().await?;
    let tag = service
        .index
        .files
        .get(b"asset.bin".as_slice())
        .ok_or("asset missing")?
        .identity
        .etag
        .clone();
    for conditional in [false, true] {
        let mut request = TestRequest::get().uri("/asset.bin");
        if conditional {
            request = request.insert_header((header::IF_NONE_MATCH, tag.clone()));
        }
        let request = request.to_http_request();
        let response = static_ui_response::serve_before(
            &request,
            &service,
            Instant::now() - Duration::from_millis(1),
            request.path(),
        );
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(to_bytes(response.into_body()).await?.is_empty());
    }
    let sampled = service
        .control
        .sample_ui_response()
        .ok_or("UI response owner missing")?;
    assert_eq!(sampled.refused_deadline.0, 2);
    drop(service);
    fixture.owner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_after_construction_cannot_publish_body_or_not_modified(
) -> Result<(), Box<dyn Error>> {
    for conditional in [false, true] {
        let fixture = Fixture::new(b"fenced public body")?;
        let service = fixture.owner.prepare().await?;
        let tag = service
            .index
            .files
            .get(b"asset.bin".as_slice())
            .ok_or("asset missing")?
            .identity
            .etag
            .clone();
        let mut request = TestRequest::get().uri("/asset.bin");
        if conditional {
            request = request.insert_header((header::IF_NONE_MATCH, tag));
        }
        let request = request.to_http_request();
        let healthy = static_ui_response::serve(&request, &service);
        assert_eq!(
            healthy.status(),
            if conditional {
                StatusCode::NOT_MODIFIED
            } else {
                StatusCode::OK
            }
        );
        drop(healthy);
        let baseline = service.control.budget.used_bytes();
        let prepared = PreparedResponse::new(
            &request,
            &service,
            Instant::now() + Duration::from_secs(5),
            request.path(),
        )
        .ok_or("request was rejected before construction")?;
        service.control.revoke(Reason::Stopping);
        let response = prepared.publish();
        assert_eq!(service.control.budget.used_bytes(), baseline);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(to_bytes(response.into_body()).await?.is_empty());
        let sampled = service
            .control
            .sample_ui_response()
            .ok_or("UI response owner missing")?;
        assert_eq!(sampled.refused_deadline.0, 0);
        drop(service);
        fixture.owner.stop().await?;
    }
    Ok(())
}

struct ListenerSupervisor {
    tasks: ProcessTasks,
    driver: JoinHandle<StdResult<()>>,
}

fn supervise_listener(
    runtime: Handle,
    cancellation: Cancellation,
) -> Result<ListenerSupervisor, Box<dyn Error>> {
    let budget = ByteBudget::try_new(64 * 1024)?;
    let tasks = ProcessTasks::new(&budget, runtime, Uuid::new_v4(), 1, cancellation)?;
    let owner = tasks.clone();
    let driver = tokio::spawn(async move { owner.registry.drive().await });
    Ok(ListenerSupervisor { tasks, driver })
}

/// Independent original root for source/HTTP tests; no process singleton is used.
fn startup() -> Result<StartupContext, Box<dyn Error>> {
    Ok(StartupContext {
        deadline: Instant::now() + Duration::from_secs(60),
        cancellation: Cancellation::scope(None, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        })?,
    })
}

#[tokio::test]
async fn process_root_cancellation_refuses_original_ui_before_native_admission(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let start = startup()?;
    let owner = UiPreparation::new(
        &settings(
            fixture._directory.path(),
            &fixture._directory.path().join("ui-store"),
            "",
        )?,
        &start,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let budget = owner.control.budget.clone();
    let baseline = budget.used_bytes();
    start.cancellation.cancel();
    let error = owner
        .prepare()
        .await
        .err()
        .ok_or("cancelled process admitted a UI worker")?;
    assert!(matches!(error.cause, UiError::Cancelled));
    assert!(matches!(*owner.state.lock().await, State::Failed(_)));
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn original_process_deadline_is_not_renewed_by_late_ui_preparation(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let settings = settings(
        fixture._directory.path(),
        &fixture._directory.path().join("ui-store"),
        "",
    )?;
    let mut start = startup()?;
    start.deadline = Instant::now() + Duration::from_secs(1);
    let owner = UiPreparation::new(
        &settings,
        &start,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    let budget = owner.control.budget.clone();
    let baseline = budget.used_bytes();
    time::sleep_until(start.deadline.into()).await;
    let error = owner
        .prepare()
        .await
        .err()
        .ok_or("UI replaced the original process deadline")?;
    assert!(matches!(error.cause, UiError::Deadline));
    assert_eq!(budget.used_bytes(), baseline);
    let again = owner
        .prepare()
        .await
        .err()
        .ok_or("late process deadline became green")?;
    assert!(Arc::ptr_eq(&error, &again));
    Ok(())
}

#[tokio::test]
async fn local_ui_retirement_never_cancels_original_process_root() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(b"expected")?;
    let start = startup()?;
    let owner = UiPreparation::new(
        &settings(
            fixture._directory.path(),
            &fixture._directory.path().join("ui-store"),
            "",
        )?,
        &start,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?;
    owner.stop().await?;
    assert!(owner.control.cancellation.is_cancelled());
    assert!(!start.cancellation.is_cancelled());
    start.check()?;
    Ok(())
}

#[tokio::test]
async fn unsolicited_actual_listener_exit_revokes_original_root_and_retains_failure(
) -> Result<(), Box<dyn Error>> {
    let socket = TcpListener::bind("127.0.0.1:0")?;
    let server = HttpServer::new(App::new)
        .workers(1)
        .disable_signals()
        .listen(socket)?
        .run();
    let start = startup()?;
    let ListenerSupervisor { tasks, driver } =
        supervise_listener(Handle::current(), start.cancellation.clone())?;
    let mut owner = ServerOwner::new(server, start.cancellation.clone(), &tasks)?;
    owner.handle.stop(false).await;
    time::timeout(Duration::from_secs(2), start.cancellation.cancelled()).await?;
    let first = owner
        .drain()
        .await
        .err()
        .ok_or("unexpected listener stop became successful retirement")?;
    let second = owner
        .drain()
        .await
        .err()
        .ok_or("unexpected listener failure became green")?;
    let (NGError::StdError(first), NGError::StdError(second)) = (first, second) else {
        return Err("listener failure lost its original shared type".into());
    };
    let first = first
        .downcast_ref::<Arc<NGError>>()
        .ok_or("missing original listener cause")?;
    let second = second
        .downcast_ref::<Arc<NGError>>()
        .ok_or("missing repeated listener cause")?;
    assert!(Arc::ptr_eq(first, second));
    let NGError::StdError(cause) = first.as_ref() else {
        return Err("listener failure lost its supervised task cause".into());
    };
    let failure = cause
        .downcast_ref::<TaskFailure<NGError>>()
        .ok_or("missing supervised HTTP listener failure")?;
    assert_eq!(failure.exit(), Some(TaskExit::UnexpectedReturn));
    tasks.registry.close();
    driver.await??;
    Ok(())
}

#[tokio::test]
async fn unpolled_actual_server_task_drop_revokes_root_and_releases_socket_after_join(
) -> Result<(), Box<dyn Error>> {
    let socket = TcpListener::bind("127.0.0.1:0")?;
    let address = socket.local_addr()?;
    let server = HttpServer::new(App::new)
        .workers(1)
        .disable_signals()
        .listen(socket)?
        .run();
    let start = startup()?;
    let worker_runtime = Builder::new_current_thread().enable_all().build()?;
    let ListenerSupervisor { tasks, driver } =
        supervise_listener(worker_runtime.handle().clone(), start.cancellation.clone())?;
    let mut owner = ServerOwner::new(server, start.cancellation.clone(), &tasks)?;
    // The dedicated executor never polls the registered server; its shutdown cancels the
    // actual task without giving a caller authority to abort a join-only component.
    worker_runtime.shutdown_background();
    time::timeout(Duration::from_secs(2), start.cancellation.cancelled()).await?;
    let error = owner
        .drain()
        .await
        .err()
        .ok_or("aborted actual task became green")?;
    let NGError::StdError(error) = error else {
        return Err("missing original shared task failure".into());
    };
    let error = error
        .downcast_ref::<Arc<NGError>>()
        .ok_or("actual JoinError was formatted away")?;
    let NGError::StdError(failure) = error.as_ref() else {
        return Err("missing supervised listener failure".into());
    };
    let joined = failure
        .source()
        .and_then(|cause| cause.downcast_ref::<JoinError>())
        .ok_or("missing original listener JoinError")?;
    assert!(joined.is_cancelled());
    tasks.registry.close();
    driver.await??;
    let released = TcpListener::bind(address)?;
    drop(released);
    Ok(())
}
