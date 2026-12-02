#[path = "../path.rs"]
mod path_tests;

#[path = "../query.rs"]
mod query_tests;

use super::*;
use actix_web::{
    http::{header, StatusCode},
    test, web, App, HttpResponse,
};
use ng_gateway_domain::domain::resource_quota::web_http_ingress::HttpIngressQuotaSource;
use serde::Deserialize;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

// The supported test system hook installs one actual original runtime domain.
tokio::task_local! {
    static TEST_EXECUTION: ng_gateway_runtime::execution::RuntimeContext;
}
struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: ng_gateway_runtime::execution::RuntimeContext,
}
impl OwnedSystem {
    fn new() -> Self {
        let original = ng_gateway_runtime::admission::ByteBudget::try_new(64 * 1024 * 1024)
            .expect("HTTP fixture original 64MiB admission");
        let (runtime, execution): (
            tokio::runtime::Runtime,
            ng_gateway_runtime::execution::RuntimeContext,
        ) = ng_gateway_runtime::execution::RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("HTTP fixture owned runtime construction")
        .into();
        let runtime = actix_web::rt::System::with_tokio_rt(move || runtime);
        Self { runtime, execution }
    }
    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}
fn test_owner(
) -> std::io::Result<ng_gateway_runtime::allocation::Shared<crate::ingress::owner::Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            ng_gateway_runtime::cancellation::Authority::new(execution.allocation_budget().clone())
                .map_err(std::io::Error::other)?;
        crate::ingress::owner::Owner::new(execution.clone(), process.into(), 32, 1)
    })
}

/// Timely HTTP body parsing must not shorten accepted business/native/output clocks.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn real_http_body_deadline_does_not_expire_accepted_work_or_output(
) -> Result<(), Box<dyn std::error::Error>> {
    let owner = test_owner()?;
    let serving = owner.clone();
    let original = owner.allocation_budget().clone();
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let address = socket.local_addr()?;
    let policy = policies("[web]\njson_body_timeout_ms=100\n")?.management;
    let native_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&native_calls);
    let server =
        actix_web::HttpServer::new(move || {
            let calls = Arc::clone(&calls);
            App::new()
            .app_data(serving.clone())
            .app_data(policy)
            .wrap(actix_web::middleware::from_fn(crate::ingress::bind_output))
            .wrap(actix_web::middleware::from_fn(crate::ingress::capture_arrival))
            .route("/{stage}", web::post().to(crate::response::handler::RetainedHandler(move |
                request: actix_web::HttpRequest,
                arrival: crate::ingress::RequestArrival,
                body: crate::ingress::RequestJson<ManagementBody>,
            | {
                let native = request.path().ends_with("native");
                let calls = Arc::clone(&calls);
                async move {
                    let host = arrival.clone();
                    arrival.run_input(body.into_inner(), move |body, context| async move {
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                        let length = if native {
                            host.blocking(context, body.padding.len(), move |length| {
                                calls.fetch_add(1, Ordering::AcqRel);
                                Ok(length)
                            }).await?
                        } else {
                            body.padding.len()
                        };
                        Ok(crate::response::WebResponse::ok(length))
                    }).await
                }
            })))
        })
        .on_connect(move |_, extensions| {
            extensions.insert(original.clone());
        })
        .workers(1)
        .disable_signals()
        .listen(socket)?
        .run();
    let handle = server.handle();
    let serving = actix_web::rt::spawn(server);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(2))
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
        let body: serde_json::Value = serde_json::from_str(&body?)?;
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
    { return Err(serde::de::Error::missing_field("padding")); },
    { return Err(serde::de::Error::missing_field("padding")); };
});

#[actix_web::rt::test(system = "OwnedSystem")]
async fn management_json_default_does_not_expand_to_native_two_mib(
) -> Result<(), Box<dyn std::error::Error>> {
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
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
        test::TestRequest::post()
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

fn policies(extra: &str) -> Result<crate::ingress::ApiJsonLimits, Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("gateway.toml");
    std::fs::write(&path, extra)?;
    let settings = ng_gateway_domain::settings::Settings::new(path.to_string_lossy().into_owned())?;
    Ok(crate::ingress::ApiJsonLimits::try_from(&settings)?)
}

fn encoded_body(bytes: usize) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let overhead = serde_json::to_vec(&serde_json::json!({"padding":""}))?.len();
    Ok(serde_json::to_vec(
        &serde_json::json!({"padding":"x".repeat(bytes.checked_sub(overhead).ok_or("fixture too small")?)}),
    )?)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn exact_management_limit_is_accepted_and_plus_one_never_calls_handler(
) -> Result<(), Box<dyn std::error::Error>> {
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let owner = test_owner()?;
    let policy = policies("")?.management;
    owner.bind_management_policy(policy)?;
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .app_data(policy)
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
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
            test::TestRequest::post()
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
) -> Result<(), Box<dyn std::error::Error>> {
    let limits = policies("")?;
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(limits.management)
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .service(
                web::resource("/configuration")
                    .app_data(limits.app_configuration)
                    .route(web::post().to(
                        |body: crate::ingress::RequestJson<ManagementBody>| async move {
                            let _ = &body.into_inner().padding;
                            HttpResponse::Ok().finish()
                        },
                    )),
            )
            .route(
                "/status",
                web::post().to(|_: crate::ingress::RequestJson<ManagementBody>| async {
                    HttpResponse::Ok().finish()
                }),
            ),
    )
    .await;
    for (path, status) in [
        ("/configuration", StatusCode::OK),
        ("/status", StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let response = test::call_service(
            &app,
            test::TestRequest::post()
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
) -> Result<(), Box<dyn std::error::Error>> {
    let limits = policies("[general.control]\nmax_request_bytes=65536\n")?;
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(limits.management)
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .service(
                web::resource("/control")
                    .app_data(limits.control)
                    .route(web::post().to(
                        |_: crate::ingress::RequestJson<ManagementBody>| async {
                            HttpResponse::Ok().finish()
                        },
                    )),
            )
            .service(
                web::resource("/permissions")
                    .app_data(limits.permissions)
                    .route(web::post().to(
                        |_: crate::ingress::RequestJson<ManagementBody>| async {
                            HttpResponse::Ok().finish()
                        },
                    )),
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
            test::TestRequest::post()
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
async fn missing_api_arrival_cannot_be_replaced_by_extraction_time(
) -> Result<(), Box<dyn std::error::Error>> {
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let app = test::init_service(App::new().app_data(test_owner()?).route(
        "/",
        web::post().to(move |_: crate::ingress::RequestJson<ManagementBody>| {
            counter.fetch_add(1, Ordering::AcqRel);
            async { HttpResponse::Ok().finish() }
        }),
    ))
    .await;
    let response = test::call_service(
        &app,
        test::TestRequest::post()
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
    request: actix_web::dev::ServiceRequest,
    next: actix_web::middleware::Next<B>,
) -> Result<actix_web::dev::ServiceResponse<B>, actix_web::Error> {
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    next.call(request).await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn nested_capture_and_authentication_delay_do_not_renew_body_deadline(
) -> Result<(), Box<dyn std::error::Error>> {
    let invoked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invoked);
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(policies("[web]\njson_body_timeout_ms=15\n")?.management)
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .wrap(actix_web::middleware::from_fn(delayed_authentication))
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(
                "/",
                web::post().to(move |_: crate::ingress::RequestJson<ManagementBody>| {
                    counter.fetch_add(1, Ordering::AcqRel);
                    async { HttpResponse::Ok().finish() }
                }),
            ),
    )
    .await;
    let response = test::call_service(
        &app,
        test::TestRequest::post()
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
) -> Result<(), Box<dyn std::error::Error>> {
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .wrap(actix_web::middleware::from_fn(delayed_authentication))
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(
                "/",
                web::get().to(|context: crate::middleware::RequestContext| async move {
                    if context.received_at.elapsed() >= std::time::Duration::from_millis(30) {
                        HttpResponse::Ok().finish()
                    } else {
                        HttpResponse::InternalServerError().finish()
                    }
                }),
            ),
    )
    .await;
    let response = test::call_service(&app, test::TestRequest::get().uri("/").to_request()).await;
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
impl crate::ingress::decode::Fixed for KnownKind {}
decode_json_object!(ClassifiedBody, false, {
    Kind / kind: KnownKind => "kind", plain,
    { return Err(serde::de::Error::missing_field("kind")); },
    { return Err(serde::de::Error::missing_field("kind")); };
});

#[actix_web::rt::test(system = "OwnedSystem")]
async fn content_type_and_native_parse_errors_have_fixed_secret_free_codes(
) -> Result<(), Box<dyn std::error::Error>> {
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(policies("")?.management)
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(
                "/",
                web::post().to(
                    |body: crate::ingress::RequestJson<ClassifiedBody>| async move {
                        let _ = &body.into_inner().kind;
                        HttpResponse::Ok().finish()
                    },
                ),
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
            test::TestRequest::post()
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

fn original_request(
    policy: crate::ingress::JsonPolicy,
) -> Result<actix_web::HttpRequest, Box<dyn std::error::Error>> {
    let request = test::TestRequest::post()
        .app_data(policy)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .to_http_request();
    let received_at = std::time::Instant::now();
    let origin = crate::ingress::owner::Owner::arrive(&test_owner()?, received_at)?;
    let business = crate::ingress::owner::Origin::business(&origin)?;
    actix_web::HttpMessage::extensions_mut(&request).insert(crate::ingress::RequestArrival {
        received_at,
        origin,
        business,
    });
    Ok(request)
}

/// The original J07 native Vec counterexample must refuse actual typed backing.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn original_j07_typed_vec_refuses_zero_remaining_quota_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = TEST_EXECUTION.with(|execution| execution.allocation_budget().clone());
    let baseline = original.used_bytes();
    let wire = b"[1]";
    let native: Vec<i32> = serde_json::from_slice(wire)?;
    let native_bytes = native.capacity() * std::mem::size_of::<i32>();
    assert_eq!(native_bytes, 16, "preserve the original native Vec witness");

    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or("could not exhaust the original process domain")?;
    let mut scope = crate::ingress::decode::Scope::new(&original);
    let mut parser = serde_json::Deserializer::from_slice(wire);
    let refused = <Vec<i32> as crate::ingress::decode::Decode>::decode(&mut scope, &mut parser);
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

    let (value, credit) = crate::ingress::decode::from_slice::<Vec<i32>>(&original, wire)?;
    assert_eq!(value, native);
    assert_eq!(
        credit.bytes(),
        value.capacity() * std::mem::size_of::<i32>()
    );
    assert_eq!(original.used_bytes(), baseline + credit.bytes());
    drop(value);
    drop(credit);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn unknown_length_chunks_reject_growth_before_deserialize(
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = encoded_body(32769)?;
    let request = original_request(policies("")?.management)?;
    assert!(!request.headers().contains_key(header::CONTENT_LENGTH));
    let chunks = bytes
        .chunks(4096)
        .map(|part| Ok::<_, actix_web::error::PayloadError>(bytes::Bytes::copy_from_slice(part)))
        .collect::<Vec<_>>();
    let stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, actix_web::error::PayloadError>>>,
    > = Box::pin(futures_util::stream::iter(chunks));
    let mut payload = actix_web::dev::Payload::from(stream);
    let result =
        crate::ingress::RequestJson::<ManagementBody>::from_request(&request, &mut payload).await;
    let error = result.err().ok_or("oversized chunked body decoded")?;
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn pending_body_is_cancelled_by_its_original_read_deadline(
) -> Result<(), Box<dyn std::error::Error>> {
    let request = original_request(policies("[web]\njson_body_timeout_ms=15\n")?.management)?;
    let stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, actix_web::error::PayloadError>>>,
    > = Box::pin(futures_util::stream::pending());
    let mut payload = actix_web::dev::Payload::from(stream);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::ingress::RequestJson::<ManagementBody>::from_request(&request, &mut payload),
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
impl crate::ingress::decode::Decode for SlowNative {
    fn decode<'de, D: serde::Deserializer<'de>>(
        scope: &mut crate::ingress::decode::Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let _text = <String as crate::ingress::decode::Decode>::decode(scope, deserializer)?;
        std::thread::sleep(std::time::Duration::from_millis(40));
        Ok(Self)
    }
    fn copy_value(
        &self,
        _: &mut crate::ingress::decode::Scope,
    ) -> Result<Self, crate::ingress::decode::Failure> {
        Ok(Self)
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn completed_native_parse_cannot_publish_after_original_deadline(
) -> Result<(), Box<dyn std::error::Error>> {
    let app = test::init_service(
        App::new()
            .app_data(test_owner()?)
            .app_data(policies("[web]\njson_body_timeout_ms=15\n")?.management)
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(
                "/",
                web::post().to(|_: crate::ingress::RequestJson<SlowNative>| async {
                    HttpResponse::Ok().finish()
                }),
            ),
    )
    .await;
    let response = test::call_service(
        &app,
        test::TestRequest::post()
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
) -> Result<(), Box<dyn std::error::Error>> {
    let request = original_request(policies("")?.engineering_small)?;
    let pool = Arc::new(tokio::sync::Semaphore::new(1));
    let data = encoded_body(64)?;
    let stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, actix_web::error::PayloadError>>>,
    > = Box::pin(futures_util::stream::iter([Ok(bytes::Bytes::from(data))]));
    let mut payload = actix_web::dev::Payload::from(stream);
    let read =
        crate::ingress::EngineeringRead::<ManagementBody>::new(&request, &mut payload, &pool)?;
    assert_eq!(pool.available_permits(), 0);
    let polled = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&polled);
    let stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, actix_web::error::PayloadError>>>,
    > = Box::pin(futures_util::stream::poll_fn(move |_| {
        observed.fetch_add(1, Ordering::AcqRel);
        std::task::Poll::Ready(None)
    }));
    let mut refused = actix_web::dev::Payload::from(stream);
    assert!(
        crate::ingress::EngineeringRead::<ManagementBody>::new(&request, &mut refused, &pool)
            .is_err()
    );
    assert_eq!(polled.load(Ordering::Acquire), 0);
    let decoded = read.await?;
    assert_eq!(decoded.value.padding.len(), 50);
    assert_eq!(pool.available_permits(), 0);
    drop(decoded);
    assert_eq!(pool.available_permits(), 1);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn invalid_http_json_settings_reject_before_resource_activation(
) -> Result<(), Box<dyn std::error::Error>> {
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
async fn standard_json_extractor_carries_its_exact_decoded_limit(
) -> Result<(), Box<dyn std::error::Error>> {
    let plain = br#"{"sample":"measured correctly"}"#;
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(64 * 1024 * 1024)?;
    let encoded = ng_gateway_compression::Compression::Gzip
        .encode(plain, &budget, |_| Ok::<_, std::io::Error>(()))?;
    for (limit, expected) in [
        (plain.len(), StatusCode::OK),
        (plain.len() - 1, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let service = test::init_service(
            App::new()
                .app_data(web::JsonConfig::default().limit(limit))
                .route(
                    "/",
                    web::post().to(|body: web::Json<serde_json::Value>| async move {
                        HttpResponse::Ok().json(body.into_inner())
                    }),
                ),
        )
        .await;
        let mut request = test::TestRequest::post()
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .insert_header((header::CONTENT_ENCODING, "gzip"))
            .set_payload(encoded.as_ref().to_vec())
            .to_request();
        // Exercise streaming admission around the decoded size rather than a known wire length.
        request.headers_mut().remove(header::CONTENT_LENGTH);
        let response = test::call_service(&service, request).await;
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            let echoed: serde_json::Value = test::read_body_json(response).await;
            assert_eq!(echoed["sample"], "measured correctly");
        }
    }
    Ok(())
}
