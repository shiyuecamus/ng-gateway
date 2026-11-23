//! Child of `extractors::ingress_tests`; reuse its real OwnedSystem/test_owner.
//! This tests actual FromRequest/App extraction against the pinned native query
//! decoder and existing validation_failure, without a Gateway or protocol peer.

use super::{test_owner, OwnedSystem};
use crate::{
    extractors::{validation_failure, ValidatedQuery},
    ingress::{
        owner::{Origin, Owner},
        RequestArrival,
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
use ng_gateway_error::web::{output_failure, WebError};
use ng_gateway_models::{
    domain::{
        action::ActionPageParams,
        app::{AppPageParams, DeleteAppRequest},
        app_sub::AppSubPageParams,
        channel::ChannelPageParams,
        common::SortParams,
        device::DevicePageParams,
        driver::{DriverPageParams, TemplateQuery},
        point::PointPageParams,
        role::RolePageParams,
        user::UserPageParams,
    },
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
    fmt,
    io::{self, Write as _},
    time::Instant,
};
use validator::Validate;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Debug is an observable projection of these twelve DTOs, which contain no maps.
/// Its actual response text is admitted before writing, just like product output.
struct DebugReply<T>(T);

impl<T: fmt::Debug> Responder for DebugReply<T> {
    type Body = BoxBody;

    fn respond_to(self, _: &HttpRequest) -> HttpResponse {
        let render = || -> io::Result<HttpResponse> {
            let output = Output::current()?;
            let mut bytes = OutputBuffer::new(output.clone())?;
            write!(&mut bytes, "{:?}", self.0)?;
            let body = BoxBody::try_new(Bytes::from_owner(bytes), output.allocation_budget())?;
            let mut response = HttpResponse::with_body(StatusCode::OK, body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; charset=utf-8"),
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

fn bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| io::Error::other("expected a complete owned body").into())
}

fn native<T: DeserializeOwned + Validate + fmt::Debug>(
    raw: &str,
) -> TestResult<(StatusCode, String, Vec<u8>)> {
    let result = web::Query::<T>::from_query(raw)
        .map_err(Error::from)
        .and_then(|value| {
            value.validate().map_err(validation_failure)?;
            Ok(value.into_inner())
        });
    match result {
        Ok(value) => Ok((
            StatusCode::OK,
            "text/plain; charset=utf-8".into(),
            format!("{value:?}").into_bytes(),
        )),
        Err(error) => {
            let response = HttpResponse::from_error(error);
            let status = response.status();
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .ok_or("native error has no content type")?
                .to_str()?
                .to_owned();
            Ok((status, content_type, bytes(response.into_body())?.to_vec()))
        }
    }
}

async fn compare<T>(cases: &[(&str, StatusCode)]) -> TestResult
where
    T: DeserializeOwned + Validate + fmt::Debug + 'static,
    ValidatedQuery<T>: FromRequest<Error = Error> + 'static,
{
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(crate::ingress::bind_output))
            .wrap(from_fn(crate::ingress::capture_arrival))
            .route(
                "/",
                web::get().to(|query: ValidatedQuery<T>| async move {
                    query
                        .into_inner()
                        .map(|value| Ok::<_, WebError>(DebugReply(value)))
                }),
            ),
    )
    .await;
    for (raw, expected_status) in cases {
        let expected = native::<T>(raw)?;
        assert_eq!(
            expected.0, *expected_status,
            "native fixture must exercise its declared branch: {raw}"
        );
        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!("/?{raw}"))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), expected.0, "{raw}");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .ok_or("actual response has no content type")?
                .to_str()?,
            expected.1
        );
        let actual = bytes(response.into_body())?;
        assert_eq!(
            &actual[..],
            expected.2.as_slice(),
            "native DTO/error text diverged: {raw}"
        );
        drop(actual);
    }
    drop(app);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn all_twelve_query_dtos_keep_native_success_fields() -> TestResult {
    compare::<RolePageParams>(&[(
        "page=1&pageSize=20&name=role&code=operator&status=0",
        StatusCode::OK,
    )])
    .await?;
    compare::<UserPageParams>(&[(
        "page=1&pageSize=20&username=user&email=a%40b.test&status=1",
        StatusCode::OK,
    )])
    .await?;
    compare::<ActionPageParams>(&[(
        "page=1&pageSize=20&name=action&command=read&deviceId=3&sortBy=name&sortOrder=desc",
        StatusCode::OK,
    )])
    .await?;
    compare::<ChannelPageParams>(&[(
        "page=1&pageSize=20&name=channel&status=0&sortBy=id&sortOrder=asc",
        StatusCode::OK,
    )])
    .await?;
    compare::<DevicePageParams>(&[(
        "page=1&pageSize=20&deviceName=device&deviceType=fixture&channelId=2&status=0&sortBy=id",
        StatusCode::OK,
    )])
    .await?;
    compare::<AppSubPageParams>(&[("page=1&pageSize=20&appId=2", StatusCode::OK)]).await?;
    compare::<DriverPageParams>(&[(
        "page=1&pageSize=20&name=driver&driverType=modbus&version=1.2.3&sdkVersion=boot",
        StatusCode::OK,
    )])
    .await?;
    compare::<AppPageParams>(&[(
        "page=1&pageSize=20&name=application&pluginId=2&status=0",
        StatusCode::OK,
    )])
    .await?;
    compare::<PointPageParams>(&[("page=1&pageSize=20&name=point&key=value&deviceId=3&type=1&dataType=3&accessMode=0&sortBy=name", StatusCode::OK)]).await?;
    compare::<SortParams>(&[("sortBy=name&sortOrder=desc", StatusCode::OK)]).await?;
    compare::<TemplateQuery>(&[("locale=zh-CN", StatusCode::OK)]).await?;
    compare::<DeleteAppRequest>(&[("expectedRevision=9223372036854775807", StatusCode::OK)]).await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn duplicates_flatten_unknown_fields_and_error_order_match_native() -> TestResult {
    compare::<ChannelPageParams>(&[
        ("page=1&pageSize=2&name=a&name=b", StatusCode::BAD_REQUEST),
        ("page=1&page=2&pageSize=2", StatusCode::BAD_REQUEST),
        (
            "page=1&pageSize=2&sortBy=id&sortBy=name",
            StatusCode::BAD_REQUEST,
        ),
        (
            "name=a&name=b&status=bad&page=1&pageSize=2",
            StatusCode::BAD_REQUEST,
        ),
        (
            "page=1&pageSize=2&unknown=+%FF&other=retained&sortOrder=desc",
            StatusCode::OK,
        ),
    ])
    .await?;
    compare::<DeleteAppRequest>(&[
        (
            "expectedRevision=1&unknown=ignored",
            StatusCode::BAD_REQUEST,
        ),
        (
            "unknown=first&expectedRevision=1&expectedRevision=2",
            StatusCode::BAD_REQUEST,
        ),
    ])
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn percent_plus_lossy_utf8_and_time_range_keep_native_semantics() -> TestResult {
    compare::<TemplateQuery>(&[
        ("locale=a+b", StatusCode::OK),
        ("locale=a%2Bb", StatusCode::OK),
        ("locale=%", StatusCode::OK),
        ("locale=%GG", StatusCode::OK),
        ("%6cocale=%FF%FE", StatusCode::OK),
        ("locale=%E7%95%8C", StatusCode::OK),
    ])
    .await?;
    compare::<ChannelPageParams>(&[
        (
            "page=1&pageSize=2&startTime=2026-01-01T00%3A00%3A00Z&endTime=2026-01-02T00%3A00%3A00Z",
            StatusCode::OK,
        ),
        (
            "page=1&pageSize=2&startTime=not-a-date",
            StatusCode::BAD_REQUEST,
        ),
        ("page=1&pageSize=2&sortOrder=%FF", StatusCode::BAD_REQUEST),
    ])
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn empty_encoded_and_boundary_numbers_keep_each_native_adapter() -> TestResult {
    compare::<ChannelPageParams>(&[
        ("page=%31&pageSize=1&status=", StatusCode::OK),
        ("page=0&pageSize=0&status=-2147483648", StatusCode::OK),
        (
            "page=4294967295&pageSize=4294967295&status=2147483647",
            StatusCode::OK,
        ),
        ("page=&pageSize=1", StatusCode::BAD_REQUEST),
        ("page=-1&pageSize=1", StatusCode::BAD_REQUEST),
        (
            "page=1&pageSize=1&status=2147483648",
            StatusCode::BAD_REQUEST,
        ),
    ])
    .await?;
    compare::<AppSubPageParams>(&[
        ("page=1&pageSize=1&appId=", StatusCode::BAD_REQUEST),
        ("page=1&pageSize=1&appId=%32", StatusCode::OK),
    ])
    .await?;
    compare::<DriverPageParams>(&[
        (
            "page=1&pageSize=1&source=0&osType=2&osArch=1",
            StatusCode::OK,
        ),
        ("page=1&pageSize=1&source=32767", StatusCode::BAD_REQUEST),
    ])
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn validation_failure_removes_values_but_keeps_native_field_code_text() -> TestResult {
    let secret = "private-query-input-must-not-appear".repeat(64);
    let raw = format!("expectedRevision={secret}");
    let expected = native::<DeleteAppRequest>(&raw)?;
    assert_eq!(expected.0, StatusCode::BAD_REQUEST);
    assert!(!String::from_utf8_lossy(&expected.2).contains("private-query-input"));
    compare::<DeleteAppRequest>(&[
        (&raw, StatusCode::BAD_REQUEST),
        ("expectedRevision=", StatusCode::BAD_REQUEST),
        ("expectedRevision=not-a-number", StatusCode::OK),
    ])
    .await?;
    compare::<ChannelPageParams>(&[("name=ignored", StatusCode::BAD_REQUEST)]).await
}

fn query_request(owner: &Shared<Owner>, raw: &str) -> TestResult<HttpRequest> {
    let request = test::TestRequest::get()
        .uri(&format!("/?{raw}"))
        .to_http_request();
    let received_at = Instant::now();
    let origin = Owner::arrive(owner, received_at)?;
    let business = Origin::business(&origin)?;
    request.extensions_mut().insert(business.clone());
    request.extensions_mut().insert(RequestArrival {
        received_at,
        origin,
        business,
    });
    Ok(request)
}

async fn extract<T>(request: &HttpRequest) -> Result<RequestInput<T>, Error>
where
    ValidatedQuery<T>: FromRequest<Error = Error>,
{
    ValidatedQuery::<T>::from_request(request, &mut Payload::None)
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
async fn query_refusal_and_recovery_use_the_same_actual_arrival_domain() -> TestResult {
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = query_request(&owner, "locale=a%2Bb%FF")?;
    let pressure = occupy(&original)?;
    let refused = extract::<TemplateQuery>(&request)
        .await
        .err()
        .ok_or("full original domain accepted query")?;
    assert_eq!(
        refused.as_response_error().status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(refused);
    drop(pressure);
    let input = extract::<TemplateQuery>(&request).await?;
    assert!(input.storage_credit().is_admitted_by(&original));
    assert_eq!(input.locale.as_deref(), Some("a+b�"));
    drop(input);
    drop(request);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn successful_query_retires_unknown_working_text_and_keeps_final_body_alias() -> TestResult {
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    // Unknown flattened text and an encoded numeric temporary must not remain
    // charged as if they were actual retained DTO text after validation returns.
    let raw = format!(
        "page=%31&pageSize=2&name=a%2Bb&sortBy=name&unknown={}",
        "+%FF".repeat(4096)
    );
    let request = query_request(&owner, &raw)?;
    let input = extract::<ChannelPageParams>(&request).await?;
    let retained = input
        .name
        .as_ref()
        .map_or(0, String::capacity)
        .checked_add(input.sort.sort_by.as_ref().map_or(0, String::capacity))
        .ok_or("fixture retained text overflow")?;
    assert_eq!(input.storage_credit().bytes(), retained);
    assert!(retained < raw.len());
    assert_eq!(input.name.as_deref(), Some("a+b"));
    let reply = input.map(|value| Ok::<_, WebError>(DebugReply(value)));
    let response = reply.respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    drop(request);
    let live = original.used_bytes();
    assert!(live > baseline);
    let alias = body.clone();
    let slice = body.slice(1..17);
    let expected = body[1..17].to_vec();
    drop(body);
    assert_eq!(original.used_bytes(), live);
    drop(alias);
    assert_eq!(original.used_bytes(), live);
    assert_eq!(&slice[..], expected.as_slice());
    drop(slice);
    assert_eq!(original.used_bytes(), baseline);

    // A DTO containing only numeric/date fields retains no input text at all.
    let request = query_request(&owner, "page=%31&pageSize=2&appId=%32&unknown=+%FF")?;
    let input = extract::<AppSubPageParams>(&request).await?;
    assert_eq!(input.storage_credit().bytes(), 0);
    drop(input);
    drop(request);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn native_query_error_and_its_wire_copy_retire_at_their_actual_last_consumers() -> TestResult
{
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let invalid = "unknown-variant-text-".repeat(512);
    let raw = format!("sortOrder={invalid}");
    let expected = native::<SortParams>(&raw)?;
    assert_eq!(expected.0, StatusCode::BAD_REQUEST);
    assert!(
        String::from_utf8_lossy(&expected.2).contains(&invalid),
        "native deserialize error is intentionally not the redacted validator path"
    );
    let request = query_request(&owner, &raw)?;
    let request_only = original.used_bytes();
    let error = extract::<SortParams>(&request)
        .await
        .err()
        .ok_or("invalid enum unexpectedly decoded")?;
    let error_live = original.used_bytes();
    assert!(
        error_live > request_only,
        "the retained native error has no original text credit"
    );

    let pressure = occupy(&original)?;
    let refused_output = error.error_response();
    assert_eq!(refused_output.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(refused_output);
    drop(pressure);
    assert_eq!(original.used_bytes(), error_live);

    // Rendering the borrowed native error must not consume its original owner.
    let first = error.error_response();
    assert_eq!(first.status(), expected.0);
    assert_eq!(
        first
            .headers()
            .get(header::CONTENT_TYPE)
            .ok_or("missing error content type")?
            .to_str()?,
        expected.1
    );
    let first = bytes(first.into_body())?;
    assert_eq!(&first[..], expected.2.as_slice());
    drop(first);
    assert_eq!(original.used_bytes(), error_live);

    // Exercise Actix's actual consuming conversion, not only Error::error_response.
    let response = HttpResponse::from_error(error);
    assert_eq!(response.status(), expected.0);
    let body = bytes(response.into_body())?;
    assert_eq!(&body[..], expected.2.as_slice());
    drop(request);
    let wire_live = original.used_bytes();
    assert!(wire_live > baseline);
    let alias = body.clone();
    let slice = body.slice(3..29);
    let expected_slice = body[3..29].to_vec();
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
