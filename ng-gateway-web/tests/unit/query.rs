//! Child of `extractors::ingress_tests`; reuse its real OwnedSystem/test_owner.
//! This tests actual FromRequest/App extraction against the pinned native query
//! decoder and existing validation_failure, without a Gateway or protocol peer.

use super::{test_owner, OwnedSystem};
use crate::{
    extractors::{query::page_window, validation_failure, ValidatedQuery},
    ingress::{
        self,
        owner::{Origin, Owner},
        RequestArrival,
    },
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
    ResponseError,
};
use bytes::Bytes;
use header::HeaderValue;
use ng_gateway_contracts::management::{
    action::ActionPageRequest,
    app::{AppDeleteRequest, AppPageRequest},
    app_sub::AppSubPageRequest,
    channel::ChannelPageRequest,
    device::DevicePageRequest,
    driver::DriverPageRequest,
    point::PointPageRequest,
    role::RolePageRequest,
    user::UserPageRequest,
};
use ng_gateway_domain::{
    domain::{common::SortParams, driver::TemplateQuery},
    web::input::RequestInput,
};
use ng_gateway_models::query::PageWindow;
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
    time::Instant,
};
use test::TestRequest;
use validator::Validate;
use web::Query;

type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

/// Debug is an observable projection of these twelve DTOs, which contain no maps.
/// Its actual response text is admitted before writing, just like product output.
struct DebugReply<T>(T);

impl<T: Debug> Responder for DebugReply<T> {
    type Body = BoxBody;

    fn respond_to(self, _: &HttpRequest) -> HttpResponse {
        let render = || -> StdResult<HttpResponse> {
            let output = Output::current()?;
            let mut bytes = OutputBuffer::new(output.clone())?;
            write!(&mut bytes, "{:?}", self.0)?;
            let body = BoxBody::try_new(Bytes::from_owner(bytes), output.allocation_budget())?;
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

fn bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| IoError::other("expected a complete owned body").into())
}

fn native<T: DeserializeOwned + Validate + Debug>(
    raw: &str,
) -> TestResult<(StatusCode, String, Vec<u8>)> {
    let result = Query::<T>::from_query(raw)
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
    T: DeserializeOwned + Validate + Debug + 'static,
    ValidatedQuery<T>: FromRequest<Error = Error> + 'static,
{
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let app = test::init_service(
        App::new()
            .app_data(owner.clone())
            .wrap(from_fn(ingress::bind_output))
            .wrap(from_fn(ingress::capture_arrival))
            .route(
                "/",
                web::get().to(handler::RetainedHandler(
                    |query: ValidatedQuery<T>| async move {
                        query
                            .into_inner()
                            .map(|value| Ok::<_, WebError>(DebugReply(value)))
                    },
                )),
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
            TestRequest::get().uri(&format!("/?{raw}")).to_request(),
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
async fn all_query_dtos_keep_native_success_fields() -> TestResult {
    compare::<RolePageRequest>(&[
        (
            "page=1&page_size=20&name=role&code=operator&status=0",
            StatusCode::OK,
        ),
        ("pageSize=20", StatusCode::BAD_REQUEST),
        ("page=1&page=2", StatusCode::BAD_REQUEST),
    ])
    .await?;
    compare::<UserPageRequest>(&[
        (
            "page=1&page_size=20&username=user&email=a%40b.test&status=1",
            StatusCode::OK,
        ),
        ("pageSize=20", StatusCode::BAD_REQUEST),
        ("username=alice&username=bob", StatusCode::BAD_REQUEST),
    ])
    .await?;
    compare::<ActionPageRequest>(&[
        (
            "page=1&page_size=20&name=action&command=read&device_id=3&sort_by=name&sort_order=desc",
            StatusCode::OK,
        ),
        ("deviceId=3", StatusCode::BAD_REQUEST),
        ("sort_order=DESC", StatusCode::BAD_REQUEST),
        (
            "start_time=2099-01-01T00%3A00%3A00Z",
            StatusCode::BAD_REQUEST,
        ),
    ])
    .await?;
    compare::<ChannelPageRequest>(&[(
        "page=1&page_size=20&name=channel&status=0&sort_by=id&sort_order=asc",
        StatusCode::OK,
    )])
    .await?;
    compare::<DevicePageRequest>(&[
        ("page=1&page_size=20&device_name=device&device_type=fixture&channel_id=2&status=0&sort_by=id", StatusCode::OK),
        ("channelId=2", StatusCode::BAD_REQUEST),
        ("sort_order=DESC", StatusCode::BAD_REQUEST),
        ("start_time=2099-01-01T00%3A00%3A00Z", StatusCode::BAD_REQUEST),
    ])
    .await?;
    compare::<AppSubPageRequest>(&[("page=1&page_size=20&app_id=2", StatusCode::OK)]).await?;
    compare::<DriverPageRequest>(&[
        (
            "page=1&page_size=20&name=driver&driver_type=modbus&version=1.2.3&sdk_version=boot",
            StatusCode::OK,
        ),
        ("driverType=modbus", StatusCode::BAD_REQUEST),
    ])
    .await?;
    compare::<AppPageRequest>(&[(
        "page=1&page_size=20&name=application&plugin_id=2&status=0",
        StatusCode::OK,
    )])
    .await?;
    compare::<PointPageRequest>(&[
        ("page=1&page_size=20&name=point&key=value&device_id=3&type=1&data_type=3&access_mode=0&sort_by=name", StatusCode::OK),
        ("sort_order=DESC", StatusCode::BAD_REQUEST),
        ("sortBy=name", StatusCode::BAD_REQUEST),
        ("start_time=2099-01-01T00%3A00%3A00Z", StatusCode::BAD_REQUEST),
    ]).await?;
    compare::<SortParams>(&[("sortBy=name&sortOrder=desc", StatusCode::OK)]).await?;
    compare::<TemplateQuery>(&[("locale=zh-CN", StatusCode::OK)]).await?;
    compare::<AppDeleteRequest>(&[("expected_revision=9223372036854775807", StatusCode::OK)]).await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn duplicates_unknown_fields_and_error_order_match_native() -> TestResult {
    compare::<ChannelPageRequest>(&[
        ("page=1&page_size=2&name=a&name=b", StatusCode::BAD_REQUEST),
        ("page=1&page=2&page_size=2", StatusCode::BAD_REQUEST),
        (
            "page=1&page_size=2&sort_by=id&sort_by=name",
            StatusCode::BAD_REQUEST,
        ),
        (
            "name=a&name=b&status=bad&page=1&page_size=2",
            StatusCode::BAD_REQUEST,
        ),
        (
            "page=1&page_size=2&unknown=+%FF&other=retained&sort_order=desc",
            StatusCode::BAD_REQUEST,
        ),
    ])
    .await?;
    compare::<AppDeleteRequest>(&[
        (
            "expected_revision=1&unknown=ignored",
            StatusCode::BAD_REQUEST,
        ),
        (
            "unknown=first&expected_revision=1&expected_revision=2",
            StatusCode::BAD_REQUEST,
        ),
        ("expectedRevision=1", StatusCode::BAD_REQUEST),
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
    compare::<AppPageRequest>(&[
        (
            "page=1&page_size=2&start_time=2026-01-01T00%3A00%3A00Z&end_time=2026-01-02T00%3A00%3A00Z",
            StatusCode::OK,
        ),
        (
            "page=1&page_size=2&start_time=not-a-date",
            StatusCode::BAD_REQUEST,
        ),
        ("page=1&page_size=2&end_time=%FF", StatusCode::BAD_REQUEST),
    ])
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn empty_encoded_and_boundary_numbers_keep_each_native_adapter() -> TestResult {
    compare::<ChannelPageRequest>(&[
        ("page=%31&page_size=1&status=", StatusCode::OK),
        ("page=0&page_size=0&status=-2147483648", StatusCode::OK),
        (
            "page=4294967295&page_size=4294967295&status=2147483647",
            StatusCode::OK,
        ),
        ("page=&page_size=1", StatusCode::OK),
        ("page=-1&page_size=1", StatusCode::OK),
        (
            "page=1&page_size=1&status=2147483648",
            StatusCode::BAD_REQUEST,
        ),
    ])
    .await?;
    compare::<AppSubPageRequest>(&[
        ("page=1&page_size=1&app_id=", StatusCode::BAD_REQUEST),
        ("page=1&page_size=1&app_id=%32", StatusCode::OK),
        (
            "start_time=2099-01-01T00%3A00%3A00Z",
            StatusCode::BAD_REQUEST,
        ),
        ("unknown=+%FF", StatusCode::BAD_REQUEST),
    ])
    .await?;
    compare::<DriverPageRequest>(&[
        (
            "page=1&page_size=1&source=0&os_type=2&os_arch=1",
            StatusCode::OK,
        ),
        ("page=1&page_size=1&source=32767", StatusCode::BAD_REQUEST),
    ])
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn validation_failure_removes_values_but_keeps_native_field_code_text() -> TestResult {
    let secret = "private-query-input-must-not-appear".repeat(64);
    let raw = format!("expected_revision={secret}");
    let expected = native::<AppDeleteRequest>(&raw)?;
    assert_eq!(expected.0, StatusCode::BAD_REQUEST);
    assert!(!String::from_utf8_lossy(&expected.2).contains("private-query-input"));
    compare::<AppDeleteRequest>(&[
        (&raw, StatusCode::BAD_REQUEST),
        ("expected_revision=", StatusCode::BAD_REQUEST),
        ("expected_revision=not-a-number", StatusCode::OK),
    ])
    .await
}

fn query_request(owner: &Shared<Owner>, raw: &str) -> TestResult<HttpRequest> {
    let request = TestRequest::get()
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

async fn role_page_result(raw: &str) -> TestResult<(StatusCode, Option<PageWindow>)> {
    let owner = test_owner()?;
    let request = query_request(&owner, raw)?;
    let result = match extract::<RolePageRequest>(&request).await {
        Ok(input) => match page_window(input.window(), input.storage_credit()) {
            Ok(window) => (StatusCode::OK, Some(window)),
            Err(error) => (error.status_code(), None),
        },
        Err(error) => (HttpResponse::from_error(error).status(), None),
    };
    drop(request);
    owner.stop().await?;
    Ok(result)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn role_page_contract_accepts_omitted_window() -> TestResult {
    assert_eq!(
        role_page_result("").await?,
        (StatusCode::OK, Some(PageWindow::new(1, 50)?)),
        "role query rejected its omitted window"
    );
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn role_page_contract_rejects_oversized_window() -> TestResult {
    for (raw, expected) in [
        (
            "page_size=500",
            (StatusCode::OK, Some(PageWindow::new(1, 500)?)),
        ),
        ("page=%2B2", (StatusCode::OK, Some(PageWindow::new(2, 50)?))),
        (
            "page=4294967295&page_size=1",
            (StatusCode::OK, Some(PageWindow::new(4294967295, 1)?)),
        ),
        (
            "page=1&page_size=501",
            (StatusCode::UNPROCESSABLE_ENTITY, None),
        ),
        ("page_size=0", (StatusCode::UNPROCESSABLE_ENTITY, None)),
        ("page=0", (StatusCode::UNPROCESSABLE_ENTITY, None)),
        ("page=-1", (StatusCode::UNPROCESSABLE_ENTITY, None)),
        ("page=4294967296", (StatusCode::UNPROCESSABLE_ENTITY, None)),
        (
            "page_size=170141183460469231731687303715884105728",
            (StatusCode::UNPROCESSABLE_ENTITY, None),
        ),
        (
            "page=170141183460469231731687303715884105728&page_size=x",
            (StatusCode::BAD_REQUEST, None),
        ),
        ("page_size=3.5", (StatusCode::BAD_REQUEST, None)),
        ("page=", (StatusCode::BAD_REQUEST, None)),
        ("pageSize=501", (StatusCode::BAD_REQUEST, None)),
        (
            "startTime=2026-11-01T00%3A00%3A00Z",
            (StatusCode::BAD_REQUEST, None),
        ),
        ("page_size=1&page_size=2", (StatusCode::BAD_REQUEST, None)),
    ] {
        assert_eq!(role_page_result(raw).await?, expected, "{raw}");
    }
    Ok(())
}

fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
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
async fn successful_query_retires_working_text_and_keeps_final_body_alias() -> TestResult {
    let owner = test_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    // Encoded query bytes and the numeric adapter's temporary text retire after extraction.
    let raw = format!(
        "page=%31&page_size=2&name=a%2Bb&sort_by=name&status={}",
        "%30".repeat(4096)
    );
    let request = query_request(&owner, &raw)?;
    let input = extract::<ChannelPageRequest>(&request).await?;
    let retained: usize = [
        input.name.as_ref(),
        input.page.as_ref(),
        input.page_size.as_ref(),
        input.sort_by.as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(String::capacity)
    .sum();
    assert_eq!(input.storage_credit().bytes(), retained);
    assert!(retained < raw.len());
    assert_eq!(input.name.as_deref(), Some("a+b"));
    assert_eq!(input.status, Some(0));
    let reply = input.map(|value| Ok::<_, WebError>(DebugReply(value)));
    let response = reply.retain_response().respond_to(&request);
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

    // The exact app filter and omitted paging fields need no owned text.
    let request = query_request(&owner, "app_id=%32")?;
    let input = extract::<AppSubPageRequest>(&request).await?;
    assert_eq!(input.storage_credit().bytes(), 0);
    drop(input);
    drop(request);
    assert_eq!(original.used_bytes(), baseline);
    let request = query_request(&owner, "page=%31&page_size=2&app_id=%32")?;
    let input = extract::<AppSubPageRequest>(&request).await?;
    let spellings = [input.page.as_ref(), input.page_size.as_ref()];
    let retained = spellings
        .into_iter()
        .flatten()
        .map(String::capacity)
        .sum::<usize>();
    assert!(retained >= 2);
    assert_eq!(input.storage_credit().bytes(), retained);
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
