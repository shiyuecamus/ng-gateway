//! Child of api::boot::plugin::receiving_tests. Compare the strict request with
//! native Actix parsing and verify the request's actual retained ownership.

use super::fixture::{web_owner, OwnedSystem, TestResult};
use crate::{
    extractors::ValidatedQuery,
    ingress::{owner::Owner, RequestArrival},
    response::{
        error::{output_failure, WebError},
        handler::RetainResponse,
    },
};
use actix_web::{
    body::{BoxBody, MessageBody},
    dev::Payload,
    http::{header, StatusCode},
    middleware::from_fn,
    test, web, App, Error, FromRequest, HttpMessage, HttpRequest, HttpResponse, Responder,
};
use bytes::Bytes;
use ng_gateway_contracts::management::plugin::PluginPageRequest;
use ng_gateway_domain::web::input::RequestInput;
use ng_gateway_runtime::{
    admission::{
        output::{Buffer as OutputBuffer, Output},
        ByteBudget,
    },
    allocation::{Buffer, Shared},
};
use std::{fmt, io, io::Write as _};

/// Debug exposes all typed fields without adding a production response schema.
struct DebugReply<T>(T);
impl<T: fmt::Debug> Responder for DebugReply<T> {
    type Body = BoxBody;
    fn respond_to(self, _: &HttpRequest) -> HttpResponse {
        let render = || -> io::Result<HttpResponse> {
            let owner = Output::current()?;
            let mut bytes = OutputBuffer::new(owner.clone())?;
            write!(&mut bytes, "{:?}", self.0)?;
            let body = BoxBody::try_new(Bytes::from_owner(bytes), owner.allocation_budget())?;
            let mut response = HttpResponse::with_body(StatusCode::OK, body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            response.head_mut().output_owner = Some(owner);
            Ok(response)
        };
        match render() {
            Ok(response) => response,
            Err(error) => output_failure(error),
        }
    }
}

fn bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| io::Error::other("expected complete query reply bytes").into())
}
fn outcome<B: MessageBody>(response: HttpResponse<B>) -> TestResult<(StatusCode, String, Bytes)> {
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .ok_or("missing query MIME")?
        .to_str()?
        .to_owned();
    Ok((status, content_type, bytes(response.into_body())?))
}

/// Parse the strict root through native Actix without the receiving adapter.
async fn native_route(query: web::Query<PluginPageRequest>) -> DebugReply<PluginPageRequest> {
    DebugReply(query.into_inner())
}
async fn admitted_route(
    query: ValidatedQuery<PluginPageRequest>,
) -> RequestInput<Result<DebugReply<PluginPageRequest>, WebError>> {
    query.into_inner().map(|value| Ok(DebugReply(value)))
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn plugin_query_keeps_native_strict_parsing_and_diagnostics() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let native = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(crate::ingress::bind_output))
            .wrap(from_fn(crate::ingress::capture_arrival))
            .route("/", web::get().to(native_route)),
    )
    .await;
    let admitted = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(crate::ingress::bind_output))
            .wrap(from_fn(crate::ingress::capture_arrival))
            .route(
                "/",
                web::get().to(crate::response::handler::RetainedHandler(admitted_route)),
            ),
    )
    .await;
    for (raw, status) in [
        ("page=1&page_size=20&name=Things%2BBoard%FF&plugin_type=thingsboard&version=1.2.3&sdk_version=boot&source=0&os_type=2&os_arch=1", StatusCode::OK),
        ("page=%31&page_size=%32&source=%30&os_arch=%31", StatusCode::OK),
        ("page=1&page_size=1&source=7", StatusCode::BAD_REQUEST),
        ("page=1&page_size=1&os_type=4", StatusCode::BAD_REQUEST),
        ("page=1&page_size=1&name=first&name=second", StatusCode::BAD_REQUEST),
        ("page=1&page=2&page_size=1", StatusCode::BAD_REQUEST),
        ("pluginType=thingsboard", StatusCode::BAD_REQUEST),
        ("unknown=+%FF", StatusCode::BAD_REQUEST),
        ("start_time=2099-01-01T00%3A00%3A00Z", StatusCode::BAD_REQUEST),
        ("", StatusCode::OK),
        ("page_size=1", StatusCode::OK),
        ("page=x&page_size=1", StatusCode::OK),
        ("page=&page_size=", StatusCode::OK),
        ("page=0&page_size=1", StatusCode::OK),
        ("page=1&page_size=0", StatusCode::OK),
        ("page=4294967295&page_size=4294967295", StatusCode::OK),
    ] {
        let uri = format!("/?{raw}");
        let expected = test::call_service(&native, test::TestRequest::get().uri(&uri).to_request())
            .await.into_parts().1;
        let expected = outcome(expected)?;
        assert_eq!(expected.0, status, "native fixture {raw}");
        let observed = test::call_service(&admitted, test::TestRequest::get().uri(&uri).to_request())
            .await.into_parts().1;
        assert_eq!(outcome(observed)?, expected, "native Plugin query outcome changed: {raw}");
    }
    drop(native);
    drop(admitted);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

/// Obtain a request from the actual router and capture_arrival before applying
/// pressure, so a refusal is attributable to receiving rather than arrival setup.
async fn received_request(owner: &Shared<Owner>, raw: &str) -> TestResult<HttpRequest> {
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(crate::ingress::bind_output))
            .wrap(from_fn(crate::ingress::capture_arrival))
            .route("/", web::get().to(|| async { HttpResponse::Ok().finish() })),
    )
    .await;
    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(&format!("/?{raw}"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let (request, response) = response.into_parts();
    drop(response);
    drop(app);
    assert!(request.extensions().get::<RequestArrival>().is_some());
    Ok(request)
}
async fn extract(request: &HttpRequest) -> Result<RequestInput<PluginPageRequest>, Error> {
    ValidatedQuery::<PluginPageRequest>::from_request(request, &mut Payload::None)
        .await
        .map(ValidatedQuery::into_inner)
}
fn occupy(original: &ByteBudget) -> io::Result<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn plugin_query_owned_strings_refuse_recover_and_retain_final_body_alias() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let raw = format!("page=%31&page_size=2&name={}&plugin_type=things%2Bboard&version=v%FF&sdk_version=sdk%2Fboot",
                      "A%2B%E9%9B%AA".repeat(256));
    let request = received_request(&owner, &raw).await?;
    let request_only = original.used_bytes();
    let pressure = occupy(&original)?;
    let error = extract(&request)
        .await
        .err()
        .ok_or("full original domain admitted Plugin query")?;
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(error);
    drop(pressure);
    assert_eq!(original.used_bytes(), request_only);
    let input = extract(&request).await?;
    assert_eq!(input.name.as_deref(), Some("A+雪".repeat(256).as_str()));
    assert_eq!(input.plugin_type.as_deref(), Some("things+board"));
    assert_eq!(input.version.as_deref(), Some("v�"));
    assert_eq!(input.sdk_version.as_deref(), Some("sdk/boot"));
    let retained = [
        input.name.as_ref(),
        input.plugin_type.as_ref(),
        input.version.as_ref(),
        input.sdk_version.as_ref(),
        input.page.as_ref(),
        input.page_size.as_ref(),
    ]
    .into_iter()
    .try_fold(0usize, |total, value| {
        total
            .checked_add(value.map_or(0, String::capacity))
            .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))
    })?;
    assert_eq!(input.storage_credit().bytes(), retained);
    assert!(retained < raw.len());
    assert!(input.storage_credit().is_admitted_by(&original));
    {
        let extensions = request.extensions();
        let arrival = extensions
            .get::<RequestArrival>()
            .ok_or("original arrival disappeared")?;
        assert!(Shared::ptr_eq(input.origin(), &arrival.business));
        assert_eq!(input.origin().received_at(), arrival.received_at);
    }
    let response = input
        .map(|value| Ok::<_, WebError>(DebugReply(value)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    drop(request);
    let live = original.used_bytes();
    assert!(live > baseline);
    let alias = body.clone();
    let slice = body.slice(3..29);
    let expected = body[3..29].to_vec();
    drop(body);
    assert_eq!(original.used_bytes(), live);
    drop(alias);
    assert_eq!(original.used_bytes(), live);
    assert_eq!(&slice[..], expected.as_slice());
    drop(slice);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
