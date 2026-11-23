//! Child of api::boot::plugin::receiving_tests. The native oracle deliberately
//! does not call Validate: Plugin previously used web::Query directly.
//! Snapshot paging errors belong to the sibling SQLite tests, not this extractor.

use super::fixture::{web_owner, OwnedSystem, TestResult};
use crate::{
    extractors::ValidatedQuery,
    ingress::{owner::Owner, RequestArrival},
};
use actix_web::{
    body::{BoxBody, MessageBody},
    dev::Payload,
    http::{header, StatusCode},
    middleware::from_fn,
    test, web, App, Error, FromRequest, HttpMessage, HttpRequest, HttpResponse, Responder,
};
use bytes::Bytes;
use ng_gateway_error::web::{output_failure, WebError};
use ng_gateway_models::{domain::plugin::PluginPageParams, web::input::RequestInput};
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

/// This route is the previous Plugin query authority, including native errors.
/// Missing/empty pagination stays a successful DTO here; no repository is called.
async fn native_route(query: web::Query<PluginPageParams>) -> DebugReply<PluginPageParams> {
    DebugReply(query.into_inner())
}
async fn admitted_route(
    query: ValidatedQuery<PluginPageParams>,
) -> RequestInput<Result<DebugReply<PluginPageParams>, WebError>> {
    query.into_inner().map(|value| Ok(DebugReply(value)))
}

struct QueryCase {
    raw: &'static str,
    native_status: StatusCode,
    added_required_validation: bool,
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn plugin_query_keeps_native_parsing_and_names_only_required_page_validation() -> TestResult {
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
            .route("/", web::get().to(admitted_route)),
    )
    .await;
    let cases = [
        QueryCase { raw: "page=1&pageSize=20&name=Things%2BBoard%FF&pluginType=thingsboard&version=1.2.3&sdkVersion=boot&source=0&osType=2&osArch=1", native_status: StatusCode::OK, added_required_validation: false },
        QueryCase { raw: "page=%31&pageSize=%32&source=%30&osArch=%31&unknown=+%FF", native_status: StatusCode::OK, added_required_validation: false },
        QueryCase { raw: "page=1&pageSize=1&source=7", native_status: StatusCode::BAD_REQUEST, added_required_validation: false },
        QueryCase { raw: "page=1&pageSize=1&osType=4", native_status: StatusCode::BAD_REQUEST, added_required_validation: false },
        QueryCase { raw: "page=1&pageSize=1&name=first&name=second", native_status: StatusCode::BAD_REQUEST, added_required_validation: false },
        QueryCase { raw: "page=1&page=2&pageSize=1", native_status: StatusCode::BAD_REQUEST, added_required_validation: false },
        QueryCase { raw: "page=x&pageSize=1", native_status: StatusCode::BAD_REQUEST, added_required_validation: false },
        QueryCase { raw: "page=1&pageSize=1&startTime=not-a-time", native_status: StatusCode::BAD_REQUEST, added_required_validation: false },
        QueryCase { raw: "", native_status: StatusCode::OK, added_required_validation: true },
        QueryCase { raw: "pageSize=1", native_status: StatusCode::OK, added_required_validation: true },
        QueryCase { raw: "page=1", native_status: StatusCode::OK, added_required_validation: true },
        QueryCase { raw: "page=&pageSize=1", native_status: StatusCode::OK, added_required_validation: true },
        QueryCase { raw: "page=1&pageSize=", native_status: StatusCode::OK, added_required_validation: true },
        QueryCase { raw: "page=&pageSize=", native_status: StatusCode::OK, added_required_validation: true },
        // These values pass Query extraction; Snapshot separately returns its named JSON 400.
        QueryCase { raw: "page=0&pageSize=1", native_status: StatusCode::OK, added_required_validation: false },
        QueryCase { raw: "page=1&pageSize=0", native_status: StatusCode::OK, added_required_validation: false },
        QueryCase { raw: "page=4294967295&pageSize=4294967295", native_status: StatusCode::OK, added_required_validation: false },
        QueryCase { raw: "page=1&pageSize=4294967295", native_status: StatusCode::OK, added_required_validation: false },
    ];
    for case in cases {
        let uri = format!("/?{}", case.raw);
        let expected = test::call_service(&native, test::TestRequest::get().uri(&uri).to_request())
            .await
            .into_parts()
            .1;
        let expected = outcome(expected)?;
        assert_eq!(
            expected.0, case.native_status,
            "native fixture {}",
            case.raw
        );
        let observed =
            test::call_service(&admitted, test::TestRequest::get().uri(&uri).to_request())
                .await
                .into_parts()
                .1;
        let observed = outcome(observed)?;
        if case.added_required_validation {
            assert_eq!(observed.0, StatusCode::BAD_REQUEST);
            assert_eq!(observed.1, "text/plain; charset=utf-8");
            assert_eq!(
                &observed.2[..],
                b"Request validation failed: page:invalid_nested_object"
            );
        } else {
            assert_eq!(
                observed, expected,
                "native Plugin query outcome changed: {}",
                case.raw
            );
        }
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
async fn extract(request: &HttpRequest) -> Result<RequestInput<PluginPageParams>, Error> {
    ValidatedQuery::<PluginPageParams>::from_request(request, &mut Payload::None)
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
async fn plugin_query_four_strings_refuse_recover_and_retain_final_body_alias() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let raw = format!("page=%31&pageSize=2&name={}&pluginType=things%2Bboard&version=v%FF&sdkVersion=sdk%2Fboot&unknown={}",
                      "A%2B%E9%9B%AA".repeat(256), "+%FF".repeat(1024));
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
