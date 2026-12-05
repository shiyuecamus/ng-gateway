//! Child of extractors::ingress_tests; reuses its real OwnedSystem/test_owner.
//! Real App routing supplies match_info and capture_arrival supplies the origin.
//! The tests cover the two admitted path DTOs after routing, not Url::new's
//! earlier URI storage, the Gateway, or any protocol/Session operation.

use super::{test_owner, OwnedSystem};
use crate::{
    extractors::{validation_failure, ValidatedPath},
    ingress::{self, owner::Owner, RequestArrival},
    response::{
        error::{output_failure, WebError},
        handler::{self, RetainResponse},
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
use header::HeaderValue;
use ng_gateway_domain::{
    domain::{common::PathId, driver::PathEntityId},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::{
        output::{Buffer as OutputBuffer, Output},
        ByteBudget,
    },
    allocation::{Buffer, Shared},
};
use serde::de::DeserializeOwned;
use std::{
    error::Error as StdError,
    fmt::Debug,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write as _},
};
use test::TestRequest;
use validator::Validate;
use web::Path;

type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
type Outcome = (StatusCode, String, Vec<u8>);

/// Compare observable typed fields without imposing a new product wire schema.
struct DebugReply<T>(T);

impl<T: Debug> Responder for DebugReply<T> {
    type Body = BoxBody;

    fn respond_to(self, _: &HttpRequest) -> HttpResponse {
        let render = || -> StdResult<HttpResponse> {
            let output = Output::current()?;
            let mut buffer = OutputBuffer::new(output.clone())?;
            write!(&mut buffer, "{:?}", self.0)?;
            let body = BoxBody::try_new(Bytes::from_owner(buffer), output.allocation_budget())?;
            let mut response = HttpResponse::with_body(StatusCode::OK, body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            response.head_mut().output_owner = Some(output);
            Ok(response)
        };
        match render() {
            Ok(response) => response,
            Err(error) => output_failure(error),
        }
    }
}

fn into_bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| IoError::other("expected the complete owned path body").into())
}

fn response_outcome<B: MessageBody>(response: HttpResponse<B>) -> TestResult<Outcome> {
    let status = response.status();
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .ok_or("path response omitted content type")?
        .to_str()?
        .to_owned();
    let body = into_bytes(response.into_body())?;
    Ok((status, mime, body.to_vec()))
}

async fn native_value<T>(request: &HttpRequest) -> Result<T, Error>
where
    T: DeserializeOwned + Validate,
{
    let value = Path::<T>::from_request(request, &mut Payload::None)
        .await?
        .into_inner();
    value.validate().map_err(validation_failure)?;
    Ok(value)
}

async fn native_route<T>(request: HttpRequest) -> Result<DebugReply<T>, Error>
where
    T: DeserializeOwned + Validate,
{
    native_value(&request).await.map(DebugReply)
}

async fn bounded_route<T>(path: ValidatedPath<T>) -> RequestInput<Result<DebugReply<T>, WebError>> {
    // This descendant test module may move the tuple field; no new production
    // into_inner API is required by the two-DTO path migration.
    path.0.map(|value| Ok(DebugReply(value)))
}

async fn compare<T>(pattern: &str, cases: &[(&str, StatusCode)]) -> TestResult
where
    T: DeserializeOwned + Validate + Debug + 'static,
    ValidatedPath<T>: FromRequest<Error = Error> + 'static,
{
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let native = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(ingress::bind_output))
            .wrap(from_fn(ingress::capture_arrival))
            .route(pattern, web::get().to(native_route::<T>)),
    )
    .await;
    let bounded = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(ingress::bind_output))
            .wrap(from_fn(ingress::capture_arrival))
            .route(
                pattern,
                web::get().to(handler::RetainedHandler(bounded_route::<T>)),
            ),
    )
    .await;
    for (uri, status) in cases {
        let expected = test::call_service(&native, TestRequest::get().uri(uri).to_request())
            .await
            .into_parts()
            .1;
        let expected = response_outcome(expected)?;
        assert_eq!(expected.0, *status, "native branch for {uri}");
        let observed = test::call_service(&bounded, TestRequest::get().uri(uri).to_request())
            .await
            .into_parts()
            .1;
        let observed = response_outcome(observed)?;
        assert_eq!(
            observed, expected,
            "native Path DTO/error mismatch for {uri}"
        );
    }
    drop(native);
    drop(bounded);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

/// Match first through the real router so quota tests can control only receiving
/// admission, after URI/match_info storage and the real arrival already exist.
async fn matched_request(
    owner: &Shared<Owner>,
    pattern: &str,
    uri: &str,
) -> TestResult<HttpRequest> {
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(ingress::bind_output))
            .wrap(from_fn(ingress::capture_arrival))
            .route(
                pattern,
                web::get().to(|| async { HttpResponse::Ok().finish() }),
            ),
    )
    .await;
    let response = test::call_service(&app, TestRequest::get().uri(uri).to_request()).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "fixture route did not match"
    );
    let (request, response) = response.into_parts();
    drop(response);
    drop(app);
    assert!(request.extensions().get::<RequestArrival>().is_some());
    Ok(request)
}

async fn extract<T>(request: &HttpRequest) -> Result<RequestInput<T>, Error>
where
    ValidatedPath<T>: FromRequest<Error = Error>,
{
    ValidatedPath::<T>::from_request(request, &mut Payload::None)
        .await
        .map(|path| path.0)
}

fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn path_i32_boundaries_signs_and_native_404_text_match_real_router() -> TestResult {
    compare::<PathId>(
        "/id/{id}",
        &[
            ("/id/-2147483648", StatusCode::OK),
            ("/id/2147483647", StatusCode::OK),
            ("/id/0", StatusCode::OK),
            ("/id/-0", StatusCode::OK),
            ("/id/+0", StatusCode::OK),
            ("/id/%2B1", StatusCode::OK),
            ("/id/%31", StatusCode::OK),
            ("/id/%2D1", StatusCode::OK),
            ("/id/2147483648", StatusCode::NOT_FOUND),
            ("/id/-2147483649", StatusCode::NOT_FOUND),
            ("/id/not-a-number", StatusCode::NOT_FOUND),
            ("/id/1+2", StatusCode::NOT_FOUND),
            ("/id/%2B", StatusCode::NOT_FOUND),
            ("/id/%FF", StatusCode::NOT_FOUND),
        ],
    )
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn path_entity_plus_percent_slash_and_lossy_text_keep_native_values() -> TestResult {
    compare::<PathEntityId>(
        "/entity/{entity}/{id}",
        &[
            ("/entity/a+b/7", StatusCode::OK),
            ("/entity/a%2Bb/7", StatusCode::OK),
            ("/entity/a%2Fb/7", StatusCode::OK),
            ("/entity/a%25b/7", StatusCode::OK),
            ("/entity/%ZZ/7", StatusCode::OK),
            ("/entity/a%2/7", StatusCode::OK),
            ("/entity/%FF/7", StatusCode::OK),
            ("/entity/%E9%9B%AA/%2D0", StatusCode::OK),
            ("/entity/a%2Fb/not-a-number", StatusCode::NOT_FOUND),
        ],
    )
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn path_pre_refusal_and_recovery_keep_the_original_arrival_domain() -> TestResult {
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = matched_request(&owner, "/entity/{entity}/{id}", "/entity/a%2Bb%2F%FF/7").await?;
    let request_only = original.used_bytes();
    let pressure = occupy(&original)?;
    let refused = extract::<PathEntityId>(&request)
        .await
        .err()
        .ok_or("full original domain admitted path receiving text")?;
    assert_eq!(
        refused.as_response_error().status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(refused);
    drop(pressure);
    assert_eq!(original.used_bytes(), request_only);

    let input = extract::<PathEntityId>(&request).await?;
    assert_eq!(input.id, 7);
    assert_eq!(input.entity, "a+b/�");
    assert!(input.storage_credit().is_admitted_by(&original));
    {
        let extensions = request.extensions();
        let arrival = extensions
            .get::<RequestArrival>()
            .ok_or("arrival disappeared")?;
        assert!(Shared::ptr_eq(input.origin(), &arrival.business));
        assert_eq!(input.origin().received_at(), arrival.received_at);
    }
    drop(input);
    drop(request);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn path_success_keeps_actual_entity_capacity_through_final_body_alias() -> TestResult {
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let encoded = "a%2Bb%2F%FF".repeat(1024);
    let uri = format!("/entity/{encoded}/7");
    let request = matched_request(&owner, "/entity/{entity}/{id}", &uri).await?;
    let input = extract::<PathEntityId>(&request).await?;
    assert_eq!(input.entity, "a+b/�".repeat(1024));
    assert_eq!(input.storage_credit().bytes(), input.entity.capacity());
    assert!(input.storage_credit().bytes() < encoded.len());
    let reply = input.map(|value| Ok::<_, WebError>(DebugReply(value)));
    let response = reply.retain_response().respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = into_bytes(response.into_body())?;
    drop(request);
    let live = original.used_bytes();
    assert!(live > baseline);
    let alias = body.clone();
    let slice = body.slice(1..19);
    let expected = body[1..19].to_vec();
    drop(body);
    assert_eq!(original.used_bytes(), live);
    drop(alias);
    assert_eq!(original.used_bytes(), live);
    assert_eq!(&slice[..], expected.as_slice());
    drop(slice);
    assert_eq!(original.used_bytes(), baseline);

    let request = matched_request(&owner, "/id/{id}", "/id/%2D0").await?;
    let input = extract::<PathId>(&request).await?;
    assert_eq!(input.id, 0);
    assert_eq!(input.storage_credit().bytes(), 0);
    drop(input);
    drop(request);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn path_native_error_and_wire_alias_retire_at_their_actual_consumers() -> TestResult {
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let invalid = "bad%2Fid%2B".repeat(512);
    let uri = format!("/id/{invalid}");
    let request = matched_request(&owner, "/id/{id}", &uri).await?;
    let native_error = native_value::<PathId>(&request)
        .await
        .err()
        .ok_or("invalid numeric fixture decoded natively")?;
    let expected = response_outcome(HttpResponse::from_error(native_error))?;
    assert_eq!(expected.0, StatusCode::NOT_FOUND);
    assert_eq!(expected.1, "text/plain; charset=utf-8");
    let request_only = original.used_bytes();
    let error = extract::<PathId>(&request)
        .await
        .err()
        .ok_or("invalid numeric fixture decoded through ValidatedPath")?;
    let error_live = original.used_bytes();
    assert!(
        error_live > request_only,
        "native error lost its original text receipt"
    );

    let pressure = occupy(&original)?;
    let refused = error.error_response();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(refused);
    drop(pressure);
    assert_eq!(original.used_bytes(), error_live);

    let first = error.error_response();
    let first = response_outcome(first)?;
    assert_eq!(first, expected);
    drop(first);
    assert_eq!(original.used_bytes(), error_live);

    // Actix's consuming conversion calls ResponseError directly, so this also
    // checks that a mapper-only owner solution cannot silently satisfy the test.
    let response = HttpResponse::from_error(error);
    assert_eq!(response.status(), expected.0);
    let body = into_bytes(response.into_body())?;
    assert_eq!(&body[..], expected.2.as_slice());
    drop(request);
    let wire_live = original.used_bytes();
    assert!(wire_live > baseline);
    let alias = body.clone();
    let slice = body.slice(3..31);
    let expected_slice = body[3..31].to_vec();
    drop(body);
    assert_eq!(original.used_bytes(), wire_live);
    drop(alias);
    assert_eq!(original.used_bytes(), wire_live);
    assert_eq!(&slice[..], expected_slice.as_slice());
    drop(slice);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
