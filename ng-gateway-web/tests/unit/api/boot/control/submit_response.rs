//! Actual submit-response/Responder components only; no Gateway or control execution.

use super::{
    list_tests::{receiving, web_owner, OwnedSystem, TestResult},
    projection::ControlOperationResponse,
    read_tests::{bytes, occupy},
    submit_response,
};
use crate::response::{error::WebError, handler::RetainResponse, WebResponse, WebResult};
use actix_web::{http::StatusCode, test, Responder, ResponseError};
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::control::ControlOperation,
    error::NGError,
    json_copy::{self, CopyError},
    web::input::RequestInput,
};
use ng_gateway_models::control::{
    binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    state::ControlOperationState,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
};
use ng_gateway_test_support::sqlite;
use serde_json::{json, Value};
use std::{io::Error as IoError, iter, mem::size_of, time::Duration};
use test::TestRequest;
use uuid::Uuid;

type Reply = RequestInput<WebResult<WebResponse<ControlOperationResponse>>>;

/// Build the actual native parser failure with its original receiving responsibility.
fn received_json_error(receiving: &Shared<DataLease>, input: &[u8]) -> TestResult<NGError> {
    match json_copy::parse_slice(receiving, input) {
        Err(CopyError::Json(error)) => Ok(NGError::Json(error)),
        _ => Err(IoError::other("expected an admitted native JSON error").into()),
    }
}

/// The final native body alias must retain the request's real data receipt.
fn assert_error_wire(
    reply: Reply,
    expected: WebError,
    original: &ByteBudget,
    baseline: usize,
) -> TestResult {
    let expected_wire = serde_json::to_vec(&expected)?;
    let request = TestRequest::get().to_http_request();
    let response = reply.retain_response().respond_to(&request);
    assert_eq!(response.status(), expected.status_code());
    assert!(response
        .head()
        .output_owner
        .as_ref()
        .is_some_and(|owner| owner.allocation_budget().is_same_domain(original)));
    let body = bytes(response.into_body())?;
    assert_eq!(body.as_ref(), expected_wire.as_slice());
    drop(request);
    let alias = body.clone();
    let retained = original.used_bytes();
    assert!(retained > baseline);
    drop(body);
    assert_eq!(original.used_bytes(), retained);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Preserve the native 500 and original Timeout 400, including complete text and labels.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn submit_json_and_timeout_keep_native_wire_and_last_alias() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let mut deep = vec![b'['; 129];
    deep.extend_from_slice(b"null");
    deep.extend(iter::repeat_n(b']', 129));
    for source in [
        b"{\"broken\":[true,".as_slice(),
        b"[1,]".as_slice(),
        b"{} trailing".as_slice(),
        b"\"\xff\"".as_slice(),
        deep.as_slice(),
    ] {
        let expected = WebError::from(NGError::Json(
            serde_json::from_slice::<Value>(source)
                .err()
                .ok_or_else(|| IoError::other("native oracle succeeded"))?,
        ));
        let WebError::InternalError(message) = &expected else {
            return Err(IoError::other("native JSON mapping changed").into());
        };
        let input = receiving(&owner)?;
        let error = received_json_error(input.storage_credit(), source)?;
        let before = input.storage_credit().bytes();
        let credit = input.storage_credit().clone();
        let reply = submit_response(input.map(|()| Err(error)));
        assert!(Shared::ptr_eq(reply.storage_credit(), &credit));
        assert_eq!(reply.storage_credit().bytes(), before + message.len());
        drop(credit);
        assert_error_wire(reply, expected, &original, baseline)?;
    }
    for duration in [
        Duration::ZERO,
        Duration::from_millis(1234),
        Duration::new(u64::MAX, 999_999_999),
    ] {
        let expected = WebError::from(NGError::Timeout(duration));
        let WebError::BadRequest(message) = &expected else {
            return Err(IoError::other("native Timeout mapping changed").into());
        };
        let input = receiving(&owner)?;
        let reply = submit_response(input.map(|()| Err(NGError::Timeout(duration))));
        assert_eq!(reply.storage_credit().bytes(), message.len());
        assert_error_wire(reply, expected, &original, baseline)?;
    }
    owner.stop().await?;
    Ok(())
}

/// Plain received DTO for the success adapter; this is not a registered operation.
fn operation(receiving: &Shared<DataLease>) -> TestResult<ControlOperation> {
    let timestamp = DateTime::<Utc>::from_timestamp(1_800_000_000, 0)
        .ok_or_else(|| IoError::other("submit response timestamp"))?;
    receiving.grow(size_of::<ControlFootprint>())?;
    let mut footprints = Vec::new();
    footprints.try_reserve_exact(1)?;
    if footprints.capacity() != 1 {
        return Err(IoError::other("submit response footprint capacity").into());
    }
    footprints.push(ControlFootprint::WholeAuthority);
    Ok(ControlOperation {
        operation_id: Uuid::from_u128(2).try_into().expect("fixture operation"),
        principal: receiving.format(format_args!("user:17"))?,
        scope: receiving.format(format_args!("control"))?,
        idempotency_key: "response-only-key".parse()?,
        client_request: sqlite::intent(&json!({"text":"界\n","same":1})),
        fingerprint: format!("{:064x}", 1).parse()?,
        completion_fingerprint: None,
        cancellation: None,
        target_snapshot: sqlite::registered_target("user:17", "field"),
        channel_id: 1i32.try_into().expect("valid fixture channel_id"),
        device_id: 2i32.try_into().expect("valid fixture device_id"),
        authority_binding_revision: i64::MAX.try_into().expect("positive revision"),
        binding: ControlBinding {
            authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(1))?,
            footprints,
            requires_termination: false,
            requires_release: false,
        },
        configuration_revision: i64::MAX.try_into().expect("positive revision"),
        deadline: timestamp,
        state: ControlOperationState::FailedBeforeDispatch,
        phase: None,
        phase_mask: 0,
        event_count: 2,
        created_at: timestamp,
        updated_at: timestamp,
    })
}

/// Existing owned messages and successful operation data move without another copy.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn submit_preserves_other_mappings_and_complete_operation_wire() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    for make in [
        NGError::ConfigurationError as fn(String) -> NGError,
        NGError::ConfigurationConflict,
        NGError::Error,
        NGError::ResourceExhausted,
    ] {
        let input = receiving(&owner)?;
        let message = input
            .storage_credit()
            .format(format_args!("Original \"message\" 界\n"))?;
        let expected = WebError::from(make(message.clone()));
        let before = input.storage_credit().bytes();
        let reply = submit_response(input.map(|()| Err(make(message))));
        assert_eq!(reply.storage_credit().bytes(), before);
        assert_error_wire(reply, expected, &original, baseline)?;
    }
    for (actual, expected) in [
        (NGError::DataAdmission, WebError::TooManyRequests),
        (NGError::ServiceUnavailable, WebError::ServiceUnavailable),
    ] {
        let input = receiving(&owner)?;
        let reply = submit_response(input.map(|()| Err(actual)));
        assert_eq!(reply.storage_credit().bytes(), 0);
        assert_error_wire(reply, expected, &original, baseline)?;
    }
    let input = receiving(&owner)?;
    let value = operation(input.storage_credit())?;
    let principal = value.principal.as_ptr();
    let expected = serde_json::to_value(WebResponse::ok(json!({
        "operation_id": value.operation_id,
        "principal": "user:17",
        "scope": "control",
        "idempotency_key": "response-only-key",
        "client_request": {"text": "界\n", "same": 1},
        "fingerprint": format!("{:064x}", 1),
        "completion_fingerprint": null,
        "cancellation": null,
        "target_snapshot": {"format":"resolved-control.1","resolution":value.target_snapshot.resolution,
            "userAuthorization":{"userId":17, "sessionId":Uuid::from_u128(7), "credentialGeneration":"1"}},
        "channel_id": 1,
        "device_id": 2,
        "authority_binding_revision": "9223372036854775807",
        "binding": {
            "authority_id": Uuid::from_u128(1),
            "footprints": [{"kind": "wholeAuthority"}],
            "requires_termination": false,
            "requires_release": false
        },
        "configuration_revision": "9223372036854775807",
        "deadline": value.deadline,
        "state": "failedBeforeDispatch",
        "phase": null,
        "phase_mask": 0,
        "event_count": "2",
        "created_at": value.created_at,
        "updated_at": value.updated_at
    })))?;
    let before = input.storage_credit().bytes();
    let reply = submit_response(input.map(|()| Ok(value)));
    let data = reply
        .as_ref()
        .map_err(|_| IoError::other("operation projection failed"))?
        .data
        .as_ref()
        .ok_or_else(|| IoError::other("operation absent"))?;
    assert_eq!(data.0.principal.as_ptr(), principal);
    assert_eq!(reply.storage_credit().bytes(), before);
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    assert_eq!(serde_json::from_slice::<Value>(&body)?, expected);
    let alias = body.clone();
    let retained = original.used_bytes();
    drop(body);
    assert!(retained > baseline);
    assert_eq!(original.used_bytes(), retained);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

/// Receiving refusal and final output refusal recover in the same original domain.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn submit_error_receiving_and_output_refuse_then_recover() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let source = b"{\"broken\":[true,";
    for json_error in [true, false] {
        let input = receiving(&owner)?;
        let error = if json_error {
            received_json_error(input.storage_credit(), source)?
        } else {
            NGError::Timeout(Duration::ZERO)
        };
        let before = input.storage_credit().bytes();
        let pressure = occupy(&original)?;
        let reply = submit_response(input.map(|()| Err(error)));
        assert!(matches!(&*reply, Err(WebError::TooManyRequests)));
        assert_eq!(reply.storage_credit().bytes(), before);
        drop(pressure);
        let response = reply
            .retain_response()
            .respond_to(&TestRequest::get().to_http_request());
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers().get("Retry-After").map(|v| v.as_bytes()),
            Some(b"1".as_slice())
        );
        let body = bytes(response.into_body())?;
        assert_eq!(body.as_ref(), br#"{"message":"Too many requests"}"#);
        drop(body);
        assert_eq!(original.used_bytes(), baseline);
    }
    let input = receiving(&owner)?;
    let error = received_json_error(input.storage_credit(), source)?;
    let reply = submit_response(input.map(|()| Err(error)));
    assert!(matches!(&*reply, Err(WebError::InternalError(_))));
    let pressure = occupy(&original)?;
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(response);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);

    let input = receiving(&owner)?;
    let error = received_json_error(input.storage_credit(), source)?;
    let expected = WebError::from(NGError::Json(
        serde_json::from_slice::<Value>(source)
            .err()
            .ok_or_else(|| IoError::other("recovery oracle succeeded"))?,
    ));
    assert_error_wire(
        submit_response(input.map(|()| Err(error))),
        expected,
        &original,
        baseline,
    )?;
    owner.stop().await?;
    Ok(())
}
