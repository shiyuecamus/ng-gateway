//! Component-level arrival/status/Responder checks; no Gateway or control execution fixture.
use crate::{
    ingress::{
        owner::{Origin, Owner},
        RequestArrival,
    },
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{
    body::MessageBody,
    dev::Payload,
    http::StatusCode,
    rt::{System, SystemRunner},
    test, Error as ActixWebError, FromRequest, HttpMessage, HttpRequest, Responder,
};
use bytes::Bytes;
use ng_gateway_domain::{
    domain::control_request::ControlServiceStatus,
    error::{NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use serde_json::{json, Value};
use std::{
    error::Error as StdError,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    time::Instant,
};
use test::TestRequest;
use tokio::runtime::{Builder, Runtime};

type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
type Reply = RequestInput<WebResult<WebResponse<ControlServiceStatus>>>;
tokio::task_local! { static TEST_EXECUTION: RuntimeContext; }

/// Own only the runtime admission domain used by the actual HTTP components.
struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("status fixture domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("status fixture runtime")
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

fn web_owner() -> StdResult<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(IoError::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}
fn request(owner: &Shared<Owner>, uri: &str) -> TestResult<HttpRequest> {
    let request = TestRequest::get().uri(uri).to_http_request();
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
async fn arrival(request: &HttpRequest) -> Result<RequestArrival, ActixWebError> {
    RequestArrival::from_request(request, &mut Payload::None).await
}
fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}
fn bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| IoError::other("status body is not complete owned bytes").into())
}

/// Admit the pure readiness projection into the actual HTTP test input.
fn receive_readiness(
    status: &mut ControlServiceStatus,
    ready: bool,
    input: &RequestInput<()>,
) -> NGResult<()> {
    if let Some(message) = status.apply_credential_readiness(ready) {
        status.fault = Some(
            input
                .storage_credit()
                .format(format_args!("{message}"))
                .map_err(|_| NGError::DataAdmission)?,
        );
    }
    Ok(())
}

/// Compose only the real fixed input, admitted text, readiness projection and Responder.
/// The coordinator's state and fault owner are independently tested in Core.
fn received_status(arrival: &RequestArrival, ready: bool, fault: Option<&str>) -> WebResult<Reply> {
    let input = arrival.fixed(())?;
    let result = (|| -> NGResult<ControlServiceStatus> {
        let fault = fault
            .map(|text| {
                input
                    .storage_credit()
                    .format(format_args!("{text}"))
                    .map_err(|_| NGError::DataAdmission)
            })
            .transpose()?;
        let mut status = ControlServiceStatus {
            available: true,
            fault,
            active_operations: 3,
            maximum_active_operations: 64,
        };
        receive_readiness(&mut status, ready, &input)?;
        Ok(status)
    })();
    Ok(input.map(|()| result.map(WebResponse::ok).map_err(WebError::from)))
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn status_fixed_arrival_ignores_query_and_missing_witness_remains_503() -> TestResult {
    let missing = TestRequest::get()
        .uri("/api/control/status?unknown=%GG&unknown=%FF&limit=not-a-number")
        .to_http_request();
    let error = arrival(&missing)
        .await
        .err()
        .ok_or_else(|| IoError::other("missing arrival accepted"))?;
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(error);
    drop(missing);
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    for uri in [
        "/api/control/status",
        "/api/control/status?unknown=%GG&unknown=%FF&limit=not-a-number",
    ] {
        let request = request(&owner, uri)?;
        let arrival = arrival(&request).await?;
        let input = arrival.fixed(())?;
        assert!(input.storage_credit().is_admitted_by(&original));
        assert!(Shared::ptr_eq(input.origin(), &arrival.business));
        assert_eq!(input.storage_credit().bytes(), 0);
        drop(input);
        let pressure = occupy(&original)?;
        assert!(matches!(arrival.fixed(()), Err(WebError::TooManyRequests)));
        drop(pressure);
        drop(arrival.fixed(())?);
        drop(arrival);
        drop(request);
        assert_eq!(original.used_bytes(), baseline);
    }
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn status_readiness_and_original_fault_wire_keep_last_body_alias() -> TestResult {
    const BOOTSTRAP: &str =
        "An enabled administrator must finish credential setup before new controls can be admitted";
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let fault = "First fault: quoted \"value\"\n界\u{7f}";
    for (ready, supplied, expected_fault) in [
        (true, None, None),
        (false, None, Some(BOOTSTRAP)),
        (false, Some(fault), Some(fault)),
        (true, Some(fault), Some(fault)),
    ] {
        let request = request(&owner, "/api/control/status")?;
        let arrival = arrival(&request).await?;
        let reply = received_status(&arrival, ready, supplied)?;
        let status = reply
            .as_ref()
            .map_err(|_| IoError::other("unexpected projection error"))?
            .data
            .as_ref()
            .ok_or_else(|| IoError::other("status missing"))?;
        assert_eq!(status.fault.as_deref(), expected_fault);
        assert_eq!(status.available, ready);
        assert!(reply.storage_credit().bytes() >= expected_fault.map_or(0, str::len));
        let response = reply.retain_response().respond_to(&request);
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response
            .head()
            .output_owner
            .as_ref()
            .is_some_and(|owner| owner.allocation_budget().is_same_domain(&original)));
        let body = bytes(response.into_body())?;
        let observed: Value = serde_json::from_slice(&body)?;
        assert_eq!(
            observed["data"],
            json!({
                "available":ready, "fault":expected_fault,
                "activeOperations":3, "maximumActiveOperations":64,
            })
        );
        drop(arrival);
        drop(request);
        let alias = body.clone();
        let retained = original.used_bytes();
        drop(body);
        assert!(retained > baseline);
        assert_eq!(original.used_bytes(), retained);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
    }
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn status_receiving_and_output_quota_refuse_then_recover_in_original_domain() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = request(&owner, "/api/control/status")?;
    let arrival = arrival(&request).await?;
    let input = arrival.fixed(())?;
    let mut status = ControlServiceStatus {
        available: true,
        fault: None,
        active_operations: 0,
        maximum_active_operations: 64,
    };
    let pressure = occupy(&original)?;
    assert!(matches!(
        receive_readiness(&mut status, false, &input),
        Err(NGError::DataAdmission)
    ));
    drop(pressure);
    receive_readiness(&mut status, false, &input)?;
    let retained_text = input.storage_credit().bytes();
    let original_fault = status
        .fault
        .as_ref()
        .ok_or_else(|| IoError::other("bootstrap fault absent"))?
        .as_ptr();
    let pressure = occupy(&original)?;
    // A retained first fault never allocates or gets replaced by bootstrap projection.
    receive_readiness(&mut status, false, &input)?;
    assert_eq!(input.storage_credit().bytes(), retained_text);
    assert_eq!(
        status.fault.as_ref().map(|text| text.as_ptr()),
        Some(original_fault)
    );
    drop(pressure);
    let reply = input.map(|()| Ok::<_, WebError>(WebResponse::ok(status)));
    let pressure = occupy(&original)?;
    let refused = reply.retain_response().respond_to(&request);
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(refused);
    drop(pressure);
    let response = received_status(&arrival, false, None)?
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    drop(arrival);
    drop(request);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
