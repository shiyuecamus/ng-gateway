use crate::{
    ingress::{
        self,
        decode::{self, Decode, Failure, Fixed, Scope},
        owner::{Origin, Owner},
        representation, ApiJsonLimits, EngineeringRead, JsonPolicy, RequestArrival, RequestJson,
    },
    middleware::RequestContext,
    response::{handler, WebResponse},
};
use ::actix_web::{
    dev::{ServiceRequest, ServiceResponse},
    middleware::{self, Next},
    rt, Error as ActixWebError, HttpRequest, HttpServer,
};
use ::bytes::Bytes;
use ::futures_util::stream as futures_util_stream;
use ::reqwest::Client;
use futures_util::{Stream, TryStreamExt};
use ng_gateway_compression::Compression;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::Shared,
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use serde_json::{Deserializer, Value};
use test::TestRequest;
use tokio::{
    runtime::{Builder, Runtime},
    sync::Semaphore,
    time,
};
use web::{Json, JsonConfig};
#[path = "../path.rs"]
mod path_tests;

#[path = "../query.rs"]
mod query_tests;

use super::*;
use actix_web::{
    body::MessageBody,
    dev::{Decompress, Payload},
    error::PayloadError,
    http::{
        header::{self, ContentEncoding},
        StatusCode,
    },
    middleware::Compress,
    rt::{System, SystemRunner},
    test, web, App, HttpMessage, HttpResponse,
};
use ng_gateway_domain::{
    domain::resource_quota::web_http_ingress::HttpIngressQuotaSource, settings::Settings,
};
use serde::{de::Error as DeserializeError, Deserialize, Deserializer as SerdeDeserializer};
use std::{
    error::Error as StdError,
    fs,
    future::Future,
    io::{Error as IoError, Result as StdResult},
    mem,
    net::TcpListener,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context as TaskContext, Poll, Waker},
    thread,
    time::{Duration, Instant},
};

// The supported test system hook installs one actual original runtime domain.
tokio::task_local! {
    static TEST_EXECUTION: RuntimeContext;
}
struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("HTTP fixture original 64MiB admission");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("HTTP fixture owned runtime construction")
                .into();
        let runtime = System::with_tokio_rt(move || runtime);
        Self { runtime, execution }
    }
    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}
fn test_owner() -> StdResult<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(IoError::other)?;
        Owner::new(execution.clone(), process.into(), 32, 1)
    })
}

/// Timely HTTP body parsing must not shorten accepted business/native/output clocks.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn real_http_body_deadline_does_not_expire_accepted_work_or_output(
) -> Result<(), Box<dyn StdError>> {
    let owner = test_owner()?;
    let serving = owner.clone();
    let original = owner.allocation_budget().clone();
    let socket = TcpListener::bind(("127.0.0.1", 0))?;
    let address = socket.local_addr()?;
    let policy = policies("[web]\njson_body_timeout_ms=100\n")?.management;
    let native_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&native_calls);
    let server = HttpServer::new(move || {
        let calls = Arc::clone(&calls);
        App::new()
            .app_data(serving.clone())
            .app_data(policy)
            .wrap(middleware::from_fn(ingress::bind_output))
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/{stage}",
                web::post().to(handler::RetainedHandler(
                    move |request: HttpRequest,
                          arrival: RequestArrival,
                          body: RequestJson<ManagementBody>| {
                        let native = request.path().ends_with("native");
                        let calls = Arc::clone(&calls);
                        async move {
                            let host = arrival.clone();
                            arrival
                                .run_input(body.into_inner(), move |body, context| async move {
                                    time::sleep(Duration::from_millis(150)).await;
                                    let length = if native {
                                        host.blocking(context, body.padding.len(), move |length| {
                                            calls.fetch_add(1, Ordering::AcqRel);
                                            Ok(length)
                                        })
                                        .await?
                                    } else {
                                        body.padding.len()
                                    };
                                    Ok(WebResponse::ok(length))
                                })
                                .await
                        }
                    },
                )),
            )
    })
    .on_connect(move |_, extensions| {
        extensions.insert(original.clone());
    })
    .workers(1)
    .disable_signals()
    .listen(socket)?
    .run();
    let handle = server.handle();
    let serving = rt::spawn(server);
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let mut outcomes = Vec::new();
    for stage in ["output", "native"] {
        let outcome = match client
            .post(format!("http://{address}/{stage}"))
            .header("content-type", "application/json")
            .body("{\"padding\":\"x\"}")
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status().as_u16();
                (
                    status,
                    response.text().await.map_err(|error| error.to_string()),
                )
            }
            Err(error) => (0, Err(error.to_string())),
        };
        outcomes.push(outcome);
    }
    drop(client);
    handle.stop(true).await;
    serving.await??;
    owner.stop().await?;
    println!(
        "REAL_HTTP_CLOCK_OUTCOMES {outcomes:?}; native_calls={}",
        native_calls.load(Ordering::Acquire)
    );
    assert_eq!(
        outcomes.iter().map(|value| value.0).collect::<Vec<_>>(),
        vec![200, 200]
    );
    assert_eq!(native_calls.load(Ordering::Acquire), 1);
    for (_, body) in outcomes {
        let body: Value = serde_json::from_str(&body?)?;
        assert_eq!(body["data"], 1);
    }
    Ok(())
}

#[derive(Deserialize, Validate)]
struct ManagementBody {
    padding: String,
}

decode_json_object!(ManagementBody, false, {
    Padding / padding: String => "padding", plain,
    { return Err(DeserializeError::missing_field("padding")); },
    { return Err(DeserializeError::missing_field("padding")); };
});

#[actix_web::rt::test(system = "OwnedSystem")]
async fn management_json_default_does_not_expand_to_native_two_mib() -> Result<(), Box<dyn StdError>>
{
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/",
                web::post().to(move |body: ValidatedJson<ManagementBody>| {
                    counter.fetch_add(1, Ordering::AcqRel);
                    async move {
                        let _ = &body.into_inner().padding;
                        HttpResponse::Ok().finish()
                    }
                }),
            ),
    )
    .await;
    let overhead = serde_json::to_vec(&serde_json::json!({"padding":""}))?.len();
    let bytes = serde_json::to_vec(&serde_json::json!({"padding":"x".repeat(32768-overhead+1)}))?;
    assert_eq!(bytes.len(), 32769);
    let response = test::call_service(
        &app,
        TestRequest::post()
            .uri("/")
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .set_payload(bytes)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(invoked.load(Ordering::Acquire), 0);
    Ok(())
}

fn policies(extra: &str) -> Result<ApiJsonLimits, Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("gateway.toml");
    fs::write(&path, extra)?;
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    Ok(ApiJsonLimits::try_from(&settings)?)
}

fn encoded_body(bytes: usize) -> Result<Vec<u8>, Box<dyn StdError>> {
    let overhead = serde_json::to_vec(&serde_json::json!({"padding":""}))?.len();
    Ok(serde_json::to_vec(
        &serde_json::json!({"padding":"x".repeat(bytes.checked_sub(overhead).ok_or("fixture too small")?)}),
    )?)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn exact_management_limit_is_accepted_and_plus_one_never_calls_handler(
) -> Result<(), Box<dyn StdError>> {
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let owner = test_owner()?;
    let policy = policies("")?.management;
    owner.bind_management_policy(policy)?;
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .app_data(policy)
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/",
                web::post().to(move |body: ValidatedJson<ManagementBody>| {
                    counter.fetch_add(1, Ordering::AcqRel);
                    async move {
                        let _ = &body.into_inner().padding;
                        HttpResponse::Ok().finish()
                    }
                }),
            ),
    )
    .await;
    for (bytes, status) in [
        (32768, StatusCode::OK),
        (32769, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let response = test::call_service(
            &app,
            TestRequest::post()
                .uri("/")
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(encoded_body(bytes)?)
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), status);
    }
    assert_eq!(invoked.load(Ordering::Acquire), 1);
    let sample = owner
        .sample_http_ingress()
        .ok_or("missing original policy")?;
    assert_eq!(sample.management_json_bytes.0, 32768);
    assert_eq!(sample.refused_json_bytes.0, 1);
    assert_eq!(sample.refused_json_capacity.0, 0);
    assert_eq!(sample.requests.used.0, 0);
    assert_eq!(sample.requests.peak.0, 1);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn app_configuration_override_preserves_management_sibling_limit(
) -> Result<(), Box<dyn StdError>> {
    let limits = policies("")?;
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(limits.management)
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .service(
                web::resource("/configuration")
                    .app_data(limits.app_configuration)
                    .route(
                        web::post().to(|body: RequestJson<ManagementBody>| async move {
                            let _ = &body.into_inner().padding;
                            HttpResponse::Ok().finish()
                        }),
                    ),
            )
            .route(
                "/status",
                web::post()
                    .to(|_: RequestJson<ManagementBody>| async { HttpResponse::Ok().finish() }),
            ),
    )
    .await;
    for (path, status) in [
        ("/configuration", StatusCode::OK),
        ("/status", StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let response = test::call_service(
            &app,
            TestRequest::post()
                .uri(path)
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(encoded_body(40000)?)
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), status);
    }
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn resource_control_and_identity_caps_are_selected_before_standard_decode(
) -> Result<(), Box<dyn StdError>> {
    let limits = policies("[general.control]\nmax_request_bytes=65536\n")?;
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(limits.management)
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .service(
                web::resource("/control")
                    .app_data(limits.control)
                    .route(web::post().to(|_: RequestJson<ManagementBody>| async {
                        HttpResponse::Ok().finish()
                    })),
            )
            .service(
                web::resource("/permissions")
                    .app_data(limits.permissions)
                    .route(web::post().to(|_: RequestJson<ManagementBody>| async {
                        HttpResponse::Ok().finish()
                    })),
            ),
    )
    .await;
    for (path, bytes, status) in [
        ("/control", 65536, StatusCode::OK),
        ("/control", 65537, StatusCode::PAYLOAD_TOO_LARGE),
        ("/permissions", 65537, StatusCode::OK),
    ] {
        let response = test::call_service(
            &app,
            TestRequest::post()
                .uri(path)
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(encoded_body(bytes)?)
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), status);
    }
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn missing_api_arrival_cannot_be_replaced_by_extraction_time() -> Result<(), Box<dyn StdError>>
{
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let app = test::init_service(App::new().app_data(test_owner()?).route(
        "/",
        web::post().to(move |_: RequestJson<ManagementBody>| {
            counter.fetch_add(1, Ordering::AcqRel);
            async { HttpResponse::Ok().finish() }
        }),
    ))
    .await;
    let response = test::call_service(
        &app,
        TestRequest::post()
            .uri("/")
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .set_payload(encoded_body(64)?)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(invoked.load(Ordering::Acquire), 0);
    Ok(())
}

async fn delayed_authentication<B>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<B>, ActixWebError> {
    time::sleep(Duration::from_millis(40)).await;
    next.call(request).await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn nested_capture_and_authentication_delay_do_not_renew_body_deadline(
) -> Result<(), Box<dyn StdError>> {
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(policies("[web]\njson_body_timeout_ms=15\n")?.management)
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .wrap(middleware::from_fn(delayed_authentication))
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/",
                web::post().to(move |_: RequestJson<ManagementBody>| {
                    counter.fetch_add(1, Ordering::AcqRel);
                    async { HttpResponse::Ok().finish() }
                }),
            ),
    )
    .await;
    let response = test::call_service(
        &app,
        TestRequest::post()
            .uri("/")
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .set_payload(encoded_body(64)?)
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(invoked.load(Ordering::Acquire), 0);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn request_context_keeps_original_arrival_through_authentication_delay(
) -> Result<(), Box<dyn StdError>> {
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .wrap(middleware::from_fn(delayed_authentication))
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/",
                web::get().to(|context: RequestContext| async move {
                    if context.received_at.elapsed() >= Duration::from_millis(30) {
                        HttpResponse::Ok().finish()
                    } else {
                        HttpResponse::InternalServerError().finish()
                    }
                }),
            ),
    )
    .await;
    let response = test::call_service(&app, TestRequest::get().uri("/").to_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[derive(Clone, Deserialize)]
enum KnownKind {
    Safe,
}
#[derive(Deserialize)]
struct ClassifiedBody {
    kind: KnownKind,
}
impl Fixed for KnownKind {}
decode_json_object!(ClassifiedBody, false, {
    Kind / kind: KnownKind => "kind", plain,
    { return Err(DeserializeError::missing_field("kind")); },
    { return Err(DeserializeError::missing_field("kind")); };
});

#[actix_web::rt::test(system = "OwnedSystem")]
async fn content_type_and_native_parse_errors_have_fixed_secret_free_codes(
) -> Result<(), Box<dyn StdError>> {
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(policies("")?.management)
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/",
                web::post().to(|body: RequestJson<ClassifiedBody>| async move {
                    let _ = &body.into_inner().kind;
                    HttpResponse::Ok().finish()
                }),
            ),
    )
    .await;
    for (content, body, status) in [
        ("text/plain", "{}", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        ("application/json", "{", StatusCode::BAD_REQUEST),
        (
            "application/json",
            "{\"kind\":\"private-input-must-not-appear\"}",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = test::call_service(
            &app,
            TestRequest::post()
                .uri("/")
                .insert_header((header::CONTENT_TYPE, content))
                .set_payload(body)
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), status);
        let body = test::read_body(response).await;
        assert!(!String::from_utf8_lossy(&body).contains("private-input-must-not-appear"));
    }
    Ok(())
}

fn original_request(policy: JsonPolicy, gzip: bool) -> Result<HttpRequest, Box<dyn StdError>> {
    let mut request = TestRequest::post()
        .app_data(policy)
        .insert_header((header::CONTENT_TYPE, "application/json"));
    if gzip {
        request = request.insert_header((header::CONTENT_ENCODING, "gzip"));
    }
    let request = request.to_http_request();
    let received_at = Instant::now();
    let origin = Owner::arrive(&test_owner()?, received_at)?;
    let business = Origin::business(&origin)?;
    HttpMessage::extensions_mut(&request).insert(RequestArrival {
        received_at,
        origin,
        business,
    });
    Ok(request)
}

/// The original J07 native Vec counterexample must refuse actual typed backing.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn original_j07_typed_vec_refuses_zero_remaining_quota_and_recovers(
) -> Result<(), Box<dyn StdError>> {
    let original = TEST_EXECUTION.with(|execution| execution.allocation_budget().clone());
    let baseline = original.used_bytes();
    let wire = b"[1]";
    let native: Vec<i32> = serde_json::from_slice(wire)?;
    let native_bytes = native.capacity() * mem::size_of::<i32>();
    assert_eq!(native_bytes, 16, "preserve the original native Vec witness");

    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or("could not exhaust the original process domain")?;
    let mut scope = Scope::new(&original);
    let mut parser = Deserializer::from_slice(wire);
    let refused = <Vec<i32> as Decode>::decode(&mut scope, &mut parser);
    assert!(
        refused.is_err(),
        "typed Vec allocated through exhausted quota"
    );
    assert!(
        scope.was_refused(),
        "native syntax errors cannot replace admission"
    );
    drop(parser);
    drop(scope);
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);

    let (value, credit) = decode::from_slice::<Vec<i32>>(&original, wire)?;
    assert_eq!(value, native);
    assert_eq!(credit.bytes(), value.capacity() * mem::size_of::<i32>());
    assert_eq!(original.used_bytes(), baseline + credit.bytes());
    drop(value);
    drop(credit);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn unknown_length_chunks_reject_growth_before_deserialize() -> Result<(), Box<dyn StdError>> {
    let bytes = encoded_body(32769)?;
    let request = original_request(policies("")?.management, false)?;
    assert!(!request.headers().contains_key(header::CONTENT_LENGTH));
    let chunks = bytes
        .chunks(4096)
        .map(|part| Ok::<_, PayloadError>(Bytes::copy_from_slice(part)))
        .collect::<Vec<_>>();
    let stream: Pin<Box<dyn Stream<Item = Result<Bytes, PayloadError>>>> =
        Box::pin(futures_util_stream::iter(chunks));
    let mut payload = Payload::from(stream);
    let result = RequestJson::<ManagementBody>::from_request(&request, &mut payload).await;
    let error = result.err().ok_or("oversized chunked body decoded")?;
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn pending_body_is_cancelled_by_its_original_read_deadline() -> Result<(), Box<dyn StdError>>
{
    let request = original_request(
        policies("[web]\njson_body_timeout_ms=15\n")?.management,
        false,
    )?;
    let stream: Pin<Box<dyn Stream<Item = Result<Bytes, PayloadError>>>> =
        Box::pin(futures_util_stream::pending());
    let mut payload = Payload::from(stream);
    let result = time::timeout(
        Duration::from_secs(1),
        RequestJson::<ManagementBody>::from_request(&request, &mut payload),
    )
    .await?;
    let error = result.err().ok_or("incomplete body became accepted")?;
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::REQUEST_TIMEOUT
    );
    Ok(())
}

struct SlowNative;
impl Decode for SlowNative {
    fn decode<'de, D: SerdeDeserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let _text = <String as Decode>::decode(scope, deserializer)?;
        thread::sleep(Duration::from_millis(40));
        Ok(Self)
    }
    fn copy_value(&self, _: &mut Scope) -> Result<Self, Failure> {
        Ok(Self)
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn completed_native_parse_cannot_publish_after_original_deadline(
) -> Result<(), Box<dyn StdError>> {
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(policies("[web]\njson_body_timeout_ms=15\n")?.management)
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/",
                web::post().to(|_: RequestJson<SlowNative>| async { HttpResponse::Ok().finish() }),
            ),
    )
    .await;
    let response = test::call_service(
        &app,
        TestRequest::post()
            .uri("/")
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .set_payload("\"slow\"")
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn engineering_count_is_acquired_before_read_and_follows_decoded_owner(
) -> Result<(), Box<dyn StdError>> {
    let request = original_request(policies("")?.engineering_small, false)?;
    let pool = Arc::new(Semaphore::new(1));
    let data = encoded_body(64)?;
    let stream: Pin<Box<dyn Stream<Item = Result<Bytes, PayloadError>>>> =
        Box::pin(futures_util_stream::iter([Ok(Bytes::from(data))]));
    let mut payload = Payload::from(stream);
    let read = EngineeringRead::<ManagementBody>::new(&request, &mut payload, &pool)?;
    assert_eq!(pool.available_permits(), 0);
    let polled = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&polled);
    let stream: Pin<Box<dyn Stream<Item = Result<Bytes, PayloadError>>>> =
        Box::pin(futures_util_stream::poll_fn(move |_| {
            observed.fetch_add(1, Ordering::AcqRel);
            Poll::Ready(None)
        }));
    let mut refused = Payload::from(stream);
    assert!(EngineeringRead::<ManagementBody>::new(&request, &mut refused, &pool).is_err());
    assert_eq!(polled.load(Ordering::Acquire), 0);
    let decoded = read.await?;
    assert_eq!(decoded.value.padding.len(), 50);
    assert_eq!(pool.available_permits(), 0);
    drop(decoded);
    assert_eq!(pool.available_permits(), 1);
    Ok(())
}

/// Cancelling a projected read must retire both its partial backing and its count permit.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn engineering_body_retires_partial_failed_and_completed_reads_once(
) -> Result<(), Box<dyn StdError>> {
    let pool = Arc::new(Semaphore::new(1));
    let budget = TEST_EXECUTION.with(|execution| execution.allocation_budget().clone());
    let baseline = budget.used_bytes();
    let policy = policies("")?.engineering_small;
    {
        let request = original_request(policy, false)?;
        let mut first = Some(Bytes::from_static(b"{\"padding\":"));
        let stream: Pin<Box<dyn Stream<Item = Result<Bytes, PayloadError>>>> =
            Box::pin(futures_util_stream::poll_fn(move |_| match first.take() {
                Some(bytes) => Poll::Ready(Some(Ok(bytes))),
                None => Poll::Pending,
            }));
        let mut payload = Payload::from(stream);
        let mut read = Box::pin(EngineeringRead::<ManagementBody>::new(
            &request,
            &mut payload,
            &pool,
        )?);
        let held = budget.used_bytes();
        assert!(read
            .as_mut()
            .poll(&mut TaskContext::from_waker(Waker::noop()))
            .is_pending());
        assert!(budget.used_bytes() > held);
        assert_eq!(pool.available_permits(), 0);
        drop(read);
        assert_eq!(pool.available_permits(), 1);
    }
    assert_eq!(budget.used_bytes(), baseline);
    for (gzip, bytes, refusal) in [
        (false, b"{".to_vec(), Some(StatusCode::BAD_REQUEST)),
        (
            true,
            b"invalid compressed bytes".to_vec(),
            Some(StatusCode::BAD_REQUEST),
        ),
        (
            false,
            encoded_body(32 * 1024 + 1)?,
            Some(StatusCode::PAYLOAD_TOO_LARGE),
        ),
        (false, encoded_body(32 * 1024)?, None),
    ] {
        let request = original_request(policy, gzip)?;
        let stream: Pin<Box<dyn Stream<Item = Result<Bytes, PayloadError>>>> =
            Box::pin(futures_util_stream::iter([Ok(Bytes::from(bytes))]));
        let mut payload = Payload::from(stream);
        let mut read = Box::pin(EngineeringRead::<ManagementBody>::new(
            &request,
            &mut payload,
            &pool,
        )?);
        let outcome = read.as_mut().await;
        match (refusal, outcome) {
            (Some(status), Err(error)) => {
                assert_eq!(error.as_response_error().status_code(), status)
            }
            (None, Ok(decoded)) => {
                assert_eq!(pool.available_permits(), 0);
                assert!(
                    read.as_mut().await.is_err(),
                    "A completed read published twice"
                );
                drop(decoded);
                assert_eq!(pool.available_permits(), 1);
            }
            _ => return Err("Wrong engineering body outcome".into()),
        }
        drop(read);
        assert_eq!(pool.available_permits(), 1);
    }
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn invalid_http_json_settings_reject_before_resource_activation(
) -> Result<(), Box<dyn StdError>> {
    for extra in [
        "[web]\nmanagement_json_bytes=0\n",
        "[web]\nmanagement_json_bytes=1048577\n",
        "[web]\njson_body_timeout_ms=0\n",
        "[web]\njson_body_timeout_ms=300001\n",
    ] {
        assert!(policies(extra).is_err());
    }
    Ok(())
}

/// Stock extractors pass their configured bound into the native decoded-data owner.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn standard_json_extractor_carries_its_exact_decoded_limit() -> Result<(), Box<dyn StdError>>
{
    let plain = br#"{"sample":"measured correctly"}"#;
    let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
    let encoded = Compression::Gzip.encode(plain, &budget, |_| Ok::<_, IoError>(()))?;
    for (limit, expected) in [
        (plain.len(), StatusCode::OK),
        (plain.len() - 1, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let service = test::init_service(
            App::new()
                .app_data(JsonConfig::default().limit(limit))
                .route(
                    "/",
                    web::post().to(|body: Json<Value>| async move {
                        HttpResponse::Ok().json(body.into_inner())
                    }),
                ),
        )
        .await;
        let mut request = TestRequest::post()
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .insert_header((header::CONTENT_ENCODING, "gzip"))
            .set_payload(encoded.as_ref().to_vec())
            .to_request();
        // Exercise streaming admission around the decoded size rather than a known wire length.
        request.headers_mut().remove(header::CONTENT_LENGTH);
        let response = test::call_service(&service, request).await;
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            let echoed: Value = test::read_body_json(response).await;
            assert_eq!(echoed["sample"], "measured correctly");
        }
    }
    Ok(())
}

/// Large materialized catalogues must either have a complete coded body
/// or refuse before a successful response can escape.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn prepared_json_charges_the_actual_window_and_refuses_before_headers(
) -> Result<(), Box<dyn StdError>> {
    let owner = test_owner()?;
    let budget = owner.allocation_budget().clone();
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(middleware::from_fn(ingress::bind_output))
            .wrap(middleware::from_fn(representation::prepare))
            .wrap(Compress::default())
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(
                "/catalog",
                web::get().to(|| async { WebResponse::ok("signal-xxxxx".repeat(10_100)) }),
            ),
    )
    .await;
    let original = budget.used_bytes();
    let input = serde_json::to_vec(&WebResponse::ok("signal-xxxxx".repeat(10_100)))?;
    let request = |coding: &str| {
        TestRequest::get()
            .uri("/catalog")
            .insert_header((header::ACCEPT_ENCODING, coding))
            .to_request()
    };
    // Leave less than the full native 22-bit stream ring but enough for the
    // input-sized quality-3 encoder, issuance and final encoded allocation.
    let held = budget
        .reserve(budget.limit() - original - 6 * 1024 * 1024)
        .ok_or("pressure")?;
    let baseline = budget.used_bytes();
    for (header_value, expected) in [
        ("br", ContentEncoding::Brotli),
        ("br;q=0.1, gzip;q=1", ContentEncoding::Gzip),
        ("deflate", ContentEncoding::Deflate),
        ("identity", ContentEncoding::Identity),
    ] {
        let answer = test::call_service(&app, request(header_value)).await;
        assert_eq!(answer.status(), StatusCode::OK);
        if expected == ContentEncoding::Identity {
            assert!(!answer.headers().contains_key(header::CONTENT_ENCODING));
        } else {
            assert_eq!(
                answer.headers().get(header::CONTENT_ENCODING),
                Some(&expected.to_header_value())
            );
            assert!(answer
                .headers()
                .get_all(header::VARY)
                .any(|v| v.as_bytes().eq_ignore_ascii_case(b"accept-encoding")));
        }
        let data = answer
            .into_body()
            .try_into_bytes()
            .map_err(|_| "a known JSON body was still streaming")?;
        let alias = data.clone();
        let stream = futures_util_stream::iter([Ok::<_, PayloadError>(data)]);
        let mut decoder = Decompress::new(stream, expected).limit(input.len());
        let mut output = Vec::new();
        while let Some(bytes) = decoder.try_next().await? {
            output.extend_from_slice(&bytes);
        }
        drop(decoder);
        assert_eq!(output, input);
        assert!(budget.used_bytes() > baseline);
        drop(alias);
        assert_eq!(budget.used_bytes(), baseline);
    }
    let tight = budget
        .reserve(budget.limit() - baseline - 640 * 1024)
        .ok_or("tight pressure")?;
    assert!(Compression::Brotli.workspace_bytes(input.len())? > 640 * 1024);
    let refused = test::try_call_service(&app, request("br")).await;
    match refused {
        Err(cause) => assert_eq!(
            cause.as_response_error().status_code(),
            StatusCode::TOO_MANY_REQUESTS
        ),
        Ok(response) => assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS),
    }
    drop(tight);
    drop(held);
    assert_eq!(budget.used_bytes(), original);
    let response = test::call_service(&app, request("zstd")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_ENCODING),
        Some(&ContentEncoding::Zstd.to_header_value())
    );
    let coded = test::read_body(response).await;
    assert!(!coded.is_empty());
    drop(coded);
    owner.stop().await?;
    assert!(owner.is_retired());
    Ok(())
}
