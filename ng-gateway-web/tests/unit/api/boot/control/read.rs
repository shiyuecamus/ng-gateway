//! Native input, permission and Responder components only; no Gateway/control fixture.
use super::{
    list_tests::{
        principal, receiving, request, web_owner, OwnedSystem, ScriptedAuthority, TestResult,
    },
    projection::ControlDetailsResponse,
    ControlReadPrincipal,
};
use crate::{
    api::boot::point,
    extractors::{ValidatedPath, ValidatedQuery},
    ingress::{self, owner::Owner, RequestArrival},
    response::{error::WebError, handler::RetainResponse, WebResponse},
};
use actix_web::{
    body::MessageBody, dev::Payload, http::StatusCode, middleware::from_fn, test, web, App, Error,
    FromRequest, HttpMessage, HttpRequest, HttpResponse, Responder, ResponseError,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use ng_gateway_contracts::management::control::{ControlByKeyRequest, ControlDetailRequest};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::{
        control::{ControlOperation, ControlOperationEvent},
        control_request::ControlOperationDetails,
    },
    rbac::AuthorizationContext,
};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
        state::ControlOperationState,
    },
    identity::OperationId,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite;
use serde_json::Value;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::size_of,
    sync::Arc,
};
use test::TestRequest;
use uuid::{NonNilUuid, Uuid};
use web::{Path, Query};

pub(super) fn bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| IoError::other("read response is not complete owned bytes").into())
}
pub(super) fn outcome<B: MessageBody>(
    response: HttpResponse<B>,
) -> TestResult<(StatusCode, String, Bytes)> {
    let status = response.status();
    let mime = response
        .headers()
        .get("content-type")
        .ok_or_else(|| IoError::other("read response MIME absent"))?
        .to_str()?
        .to_owned();
    Ok((status, mime, bytes(response.into_body())?))
}
pub(super) fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}
pub(super) async fn matched_request(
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
    assert_eq!(response.status(), StatusCode::OK);
    let (request, response) = response.into_parts();
    drop(response);
    drop(app);
    assert!(request.extensions().get::<RequestArrival>().is_some());
    Ok(request)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn uuid_path_keeps_native_scalar_cardinality_nil_and_error_text() -> TestResult {
    let owner = web_owner()?;
    for (pattern, uri, success) in [
        (
            "/read/{id}",
            "/read/550e8400-e29b-41d4-a716-446655440000",
            true,
        ),
        (
            "/read/{id}",
            "/read/550E8400-E29B-41D4-A716-446655440000",
            true,
        ),
        ("/read/{id}", "/read/550e8400e29b41d4a716446655440000", true),
        (
            "/read/{id}",
            "/read/urn%3Auuid%3A550e8400-e29b-41d4-a716-446655440000",
            true,
        ),
        (
            "/read/{id}",
            "/read/%7B550e8400-e29b-41d4-a716-446655440000%7D",
            true,
        ),
        (
            "/read/{id}",
            "/read/00000000-0000-0000-0000-000000000000",
            false,
        ),
        ("/read/{id}", "/read/bad", false),
        ("/read/{id}", "/read/%FF", false),
        (
            "/read/{id}",
            "/read/550e8400-e29b-41d4-a716-44665544000",
            false,
        ),
        ("/read", "/read", false),
        (
            "/read/{first}/{second}",
            "/read/550e8400-e29b-41d4-a716-446655440000/extra",
            false,
        ),
    ] {
        let request = matched_request(&owner, pattern, uri).await?;
        let expected = Path::<NonNilUuid>::from_request(&request, &mut Payload::None).await;
        let actual =
            ValidatedPath::<ControlDetailRequest>::from_request(&request, &mut Payload::None).await;
        assert_eq!(expected.is_ok(), success, "native branch: {uri}");
        match (expected, actual) {
            (Ok(expected), Ok(actual)) => {
                let actual = actual.into_inner();
                assert_eq!(Uuid::from(actual.0), expected.into_inner().get());
                assert_eq!(actual.storage_credit().bytes(), 0);
                assert!(actual
                    .storage_credit()
                    .is_admitted_by(owner.allocation_budget()));
            }
            (Err(expected), Err(actual)) => {
                let expected = outcome(HttpResponse::from_error(expected))?;
                let actual = outcome(HttpResponse::from_error(actual))?;
                assert_eq!(expected.0, StatusCode::NOT_FOUND);
                assert_eq!(actual, expected, "native scalar failure: {uri}");
            }
            _ => return Err(IoError::other("native UUID extraction diverged").into()),
        }
    }
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn uuid_path_receiving_refuses_recovers_and_retains_final_wire_alias() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = matched_request(
        &owner,
        "/read/{id}",
        "/read/00000000-0000-0000-0000-000000000001",
    )
    .await?;
    let pressure = occupy(&original)?;
    let error = ValidatedPath::<ControlDetailRequest>::from_request(&request, &mut Payload::None)
        .await
        .err()
        .ok_or_else(|| IoError::other("full UUID receiving domain accepted"))?;
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(error);
    drop(pressure);
    let input = ValidatedPath::<ControlDetailRequest>::from_request(&request, &mut Payload::None)
        .await?
        .into_inner();
    assert_eq!(Uuid::from(input.0), Uuid::from_u128(1));
    let response = input
        .map(|ControlDetailRequest(id)| Ok::<_, WebError>(WebResponse::ok(id)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?["data"],
        "00000000-0000-0000-0000-000000000001"
    );
    drop(request);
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

#[actix_web::rt::test(system = "OwnedSystem")]
async fn identity_query_keeps_native_required_unknown_duplicate_and_backend_invalid_values(
) -> TestResult {
    let owner = web_owner()?;
    for (raw, success) in [
        ("idempotency_key=known", true),
        ("idempotency_key=", true),
        ("idempotency_key=%00", true),
        ("idempotency_key=a%2Bb%FF", true),
        ("", false),
        ("unknown=x", false),
        ("idempotency_key=a&idempotency_key=b", false),
        ("idempotency_key=a&unknown=x", false),
        ("unknown=x&idempotency_key=a", false),
        ("idempotencyKey=a", false),
    ] {
        let expected = Query::<ControlByKeyRequest>::from_query(raw).map_err(Error::from);
        assert_eq!(expected.is_ok(), success);
        let request = request(&owner, raw)?;
        let actual =
            ValidatedQuery::<ControlByKeyRequest>::from_request(&request, &mut Payload::None).await;
        match (expected, actual) {
            (Ok(expected), Ok(actual)) => {
                let actual = actual.into_inner();
                assert_eq!(actual.idempotency_key, expected.idempotency_key);
                assert_eq!(
                    actual.storage_credit().bytes(),
                    actual.idempotency_key.capacity()
                );
            }
            (Err(expected), Err(actual)) => {
                let expected = outcome(HttpResponse::from_error(expected))?;
                let actual = outcome(HttpResponse::from_error(actual))?;
                assert_eq!(expected.0, StatusCode::BAD_REQUEST);
                assert_eq!(actual, expected);
            }
            _ => return Err(IoError::other("native identity query diverged").into()),
        }
    }
    let raw = format!("idempotency_key={}", "x".repeat(1024));
    let request = request(&owner, &raw)?;
    let value = ValidatedQuery::<ControlByKeyRequest>::from_request(&request, &mut Payload::None)
        .await?
        .into_inner();
    assert_eq!(
        value.idempotency_key.len(),
        1024,
        "backend identity bound must not move into Web"
    );
    drop(value);
    drop(request);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn by_key_principal_transfer_is_zero_recharge_and_null_response_keeps_original_owner(
) -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = request(&owner, "idempotency_key=a%2Bb")?;
    let pressure = occupy(&original)?;
    let error = ValidatedQuery::<ControlByKeyRequest>::from_request(&request, &mut Payload::None)
        .await
        .err()
        .ok_or_else(|| IoError::other("full identity receiving domain accepted"))?;
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(error);
    drop(pressure);
    let input = ValidatedQuery::<ControlByKeyRequest>::from_request(&request, &mut Payload::None)
        .await?
        .into_inner();
    let principal = ControlReadPrincipal {
        user_id: 17,
        credential_generation: 29,
    };
    let text = principal.owner(input.storage_credit())?;
    let pressure = occupy(&original)?;
    let used = original.used_bytes();
    let text = text.transfer(input.storage_credit())?;
    assert_eq!(original.used_bytes(), used);
    let input = input.map(|query| (text, query.idempotency_key));
    assert_eq!((&input.0[..], &input.1[..]), ("user:17", "a+b"));
    drop(pressure);
    // A missing by-key result remains200/null, with the same accepted input receipt.
    let response = input
        .map(|_| Ok::<_, WebError>(WebResponse::ok(None::<ControlDetailsResponse>)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    let json: Value = serde_json::from_slice(&body)?;
    assert!(json
        .as_object()
        .ok_or_else(|| IoError::other("wire object absent"))?
        .contains_key("data"));
    assert!(json["data"].is_null());
    drop(request);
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

#[actix_web::rt::test(system = "OwnedSystem")]
async fn point_permission_preserves_three_observations_short_circuit_and_first_error() -> TestResult
{
    let owner = web_owner()?;
    let identity = ControlReadPrincipal {
        user_id: 17,
        credential_generation: 29,
    };
    for outcomes in [
        vec![Some(true)],
        vec![Some(false), Some(true)],
        vec![Some(false), Some(false), Some(true)],
        vec![Some(false), Some(false), Some(false)],
        vec![None],
        vec![Some(false), None],
        vec![Some(false), Some(false), None],
    ] {
        let actual = ScriptedAuthority::new(&outcomes);
        let baseline = Arc::new(ScriptedAuthority::new(&outcomes));
        let expected = point::execution_rule()?
            .check(
                "POST",
                "/control/operations/{id}/cancel",
                AuthorizationContext {
                    principal: Arc::new(principal()),
                    authority: Arc::clone(&baseline) as Arc<dyn AuthenticationAuthority>,
                },
            )
            .await;
        let input = receiving(&owner)?;
        let before = owner.allocation_budget().used_bytes();
        let observed = identity
            .may_write_point(&actual, input.storage_credit())
            .await;
        match (expected, observed) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(actual, expected);
                assert_eq!(owner.allocation_budget().used_bytes(), before);
            }
            (Err(expected), Err(actual)) => {
                assert_eq!(actual.status_code(), StatusCode::FORBIDDEN);
                assert_eq!(actual.to_string(), WebError::from(expected).to_string());
            }
            _ => return Err(IoError::other("point permission result diverged").into()),
        }
        assert_eq!(actual.observed()?, baseline.observed()?);
    }
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn point_permission_quota_refuses_before_authority_and_recovers_without_new_domain(
) -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let input = receiving(&owner)?;
    let identity = ControlReadPrincipal {
        user_id: 17,
        credential_generation: 29,
    };
    let authority = ScriptedAuthority::new(&[Some(false), Some(false), Some(true)]);
    let pressure = occupy(&original)?;
    assert!(matches!(
        identity
            .may_write_point(&authority, input.storage_credit())
            .await,
        Err(WebError::TooManyRequests)
    ));
    assert!(authority.observed()?.is_empty());
    drop(pressure);
    assert!(
        identity
            .may_write_point(&authority, input.storage_credit())
            .await?
    );
    assert_eq!(authority.observed()?.len(), 3);
    drop(input);
    owner.stop().await?;
    Ok(())
}

/// Plain retained DTO fixture; every owned String and Vec is admitted before allocation.
fn details_value(receiving: &DataLease) -> TestResult<ControlOperationDetails> {
    let timestamp = DateTime::<Utc>::from_timestamp(1_800_000_000, 0)
        .ok_or_else(|| IoError::other("timestamp fixture"))?;
    let operation_id = OperationId::try_from(Uuid::from_u128(2))?;
    receiving.grow(size_of::<ControlFootprint>())?;
    let mut footprints = Vec::new();
    footprints.try_reserve_exact(1)?;
    if footprints.capacity() != 1 {
        return Err(IoError::other("footprint capacity fixture").into());
    }
    footprints.push(ControlFootprint::Range {
        space: receiving.format(format_args!("fixture"))?,
        start: 0,
        end_exclusive: i64::MAX as u64,
    });
    let operation = ControlOperation {
        operation_id,
        principal: receiving.format(format_args!("user:17"))?,
        scope: receiving.format(format_args!("control"))?,
        idempotency_key: "retained-key".parse()?,
        client_request: sqlite::intent(&Value::Null),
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
        state: ControlOperationState::Registered,
        phase: None,
        phase_mask: 0,
        event_count: 1,
        created_at: timestamp,
        updated_at: timestamp,
    };
    receiving.grow(size_of::<ControlOperationEvent>())?;
    let mut events = Vec::new();
    events.try_reserve_exact(1)?;
    if events.capacity() != 1 {
        return Err(IoError::other("event capacity fixture").into());
    }
    events.push(ControlOperationEvent {
        operation_id,
        sequence: 1,
        completion_fingerprint: None,
        cancellation: None,
        previous_state: None,
        state: ControlOperationState::Registered,
        phase: None,
        actor: Some(receiving.format(format_args!("user:17"))?),
        reason: receiving.format(format_args!("Historical \"reason\" 界\n"))?,
        evidence: None,
        recorded_at: timestamp,
    });
    Ok(ControlOperationDetails {
        can_cancel: false,
        operation,
        events,
        current_observation: None,
        feedback: Vec::new(),
    })
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn retained_details_decimal_wire_and_last_alias_survive_output_refusal_and_recovery(
) -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let input = receiving(&owner)?;
    let value = details_value(input.storage_credit())?;
    let response = input
        .map(|_| Ok::<_, WebError>(WebResponse::ok(ControlDetailsResponse(value))))
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    let wire: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        wire["data"]["operation"]["authority_binding_revision"],
        "9223372036854775807"
    );
    assert_eq!(
        wire["data"]["operation"]["configuration_revision"],
        "9223372036854775807"
    );
    assert_eq!(wire["data"]["operation"]["event_count"], "1");
    assert_eq!(wire["data"]["events"][0]["sequence"], "1");
    assert_eq!(
        wire["data"]["operation"]["binding"]["footprints"][0]["end_exclusive"],
        "9223372036854775807"
    );
    assert_eq!(
        wire["data"]["events"][0]["reason"],
        "Historical \"reason\" 界\n"
    );
    assert!(wire["data"]
        .get("current_observation")
        .is_some_and(Value::is_null));
    assert!(wire["data"].get("canCancel").is_none());
    let alias = body.clone();
    let retained = original.used_bytes();
    drop(body);
    assert!(retained > baseline);
    assert_eq!(original.used_bytes(), retained);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    let input = receiving(&owner)?;
    let value = details_value(input.storage_credit())?;
    let reply = input.map(|_| Ok::<_, WebError>(WebResponse::ok(ControlDetailsResponse(value))));
    let pressure = occupy(&original)?;
    let refused = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(refused);
    drop(pressure);
    let input = receiving(&owner)?;
    let value = details_value(input.storage_credit())?;
    let response = input
        .map(|_| Ok::<_, WebError>(WebResponse::ok(ControlDetailsResponse(value))))
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
