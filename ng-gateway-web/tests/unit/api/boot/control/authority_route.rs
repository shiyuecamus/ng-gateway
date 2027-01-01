//! Native path and original-domain Responder components; no Gateway, database or control execution.
use super::{
    list_tests::{receiving, web_owner, OwnedSystem, TestResult},
    read_tests::{bytes, matched_request, occupy, outcome},
};
use crate::{
    extractors::ValidatedPath,
    response::{error::WebError, handler::RetainResponse, WebResponse},
};
use actix_web::{
    dev::Payload, http::StatusCode, test, web, Error, FromRequest, HttpResponse, Responder,
};
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::control::{ControlAuthority, ControlRouteBinding, ControlVerificationState},
    error::{storage::StorageError, NGError},
};
use ng_gateway_models::control::binding::{ControlBindingError, PhysicalAuthorityId};
use ng_gateway_repository::control_operation::ControlError;
use ng_gateway_runtime::admission::DataLease;
use sea_orm::DbErr;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{fmt::Debug, io::Error as IoError, mem::size_of};
use test::TestRequest;
use uuid::Uuid;
use web::Path;

async fn compare_native<T>(cases: &[(&str, &str, bool)]) -> TestResult
where
    T: DeserializeOwned + Debug + PartialEq + 'static,
    ValidatedPath<T>: FromRequest<Error = Error>,
{
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    for (pattern, uri, success) in cases {
        let request = matched_request(&owner, pattern, uri).await?;
        let expected = Path::<T>::from_request(&request, &mut Payload::None).await;
        let actual = ValidatedPath::<T>::from_request(&request, &mut Payload::None).await;
        assert_eq!(expected.is_ok(), *success, "native branch: {uri}");
        match (expected, actual) {
            (Ok(expected), Ok(actual)) => {
                let input = actual.into_inner();
                assert_eq!(*input, expected.into_inner());
                assert_eq!(input.storage_credit().bytes(), 0);
                assert!(input.storage_credit().is_admitted_by(&original));
            }
            (Err(expected), Err(actual)) => {
                let expected = outcome(HttpResponse::from_error(expected))?;
                let actual = outcome(HttpResponse::from_error(actual))?;
                assert_eq!(expected.0, StatusCode::NOT_FOUND);
                assert_eq!(actual, expected, "native first error: {uri}");
            }
            _ => return Err(IoError::other("authority/route native path diverged").into()),
        }
    }
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn authority_path_preserves_native_uuid_nil_cardinality_and_ignored_query() -> TestResult {
    let long = format!("/authority/{}", "x".repeat(4096));
    compare_native::<PhysicalAuthorityId>(&[
        (
            "/authority/{id}",
            "/authority/550e8400-e29b-41d4-a716-446655440000",
            true,
        ),
        (
            "/authority/{id}",
            "/authority/550E8400-E29B-41D4-A716-446655440000",
            true,
        ),
        (
            "/authority/{id}",
            "/authority/550e8400e29b41d4a716446655440000",
            true,
        ),
        (
            "/authority/{id}",
            "/authority/urn%3Auuid%3A550e8400-e29b-41d4-a716-446655440000",
            true,
        ),
        (
            "/authority/{id}",
            "/authority/%7B550e8400-e29b-41d4-a716-446655440000%7D",
            true,
        ),
        (
            "/authority/{id}",
            "/authority/550e8400-e29b-41d4-a716-446655440000?unknown=%GG&unknown=%FF&limit=bad",
            true,
        ),
        (
            "/authority/{id}",
            "/authority/00000000-0000-0000-0000-000000000000",
            false,
        ),
        (
            "/authority/{id}",
            "/authority/00000000000000000000000000000000",
            false,
        ),
        ("/authority/{id}", "/authority/bad", false),
        ("/authority/{id}", "/authority/%FF", false),
        ("/authority/{id}", "/authority/%E7%95%8C", false),
        (
            "/authority/{id}",
            "/authority/550e8400-e29b-41d4-a716-44665544000",
            false,
        ),
        ("/authority/{id}", &long, false),
        ("/authority", "/authority", false),
        (
            "/authority/{id}/{extra}",
            "/authority/550e8400-e29b-41d4-a716-446655440000/second",
            false,
        ),
    ])
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn route_path_preserves_native_signed_i32_cardinality_and_ignored_query() -> TestResult {
    let long = format!("/route/{}", "9".repeat(4096));
    compare_native::<i32>(&[
        ("/route/{device_id}", "/route/0", true),
        ("/route/{device_id}", "/route/-0", true),
        ("/route/{device_id}", "/route/-1", true),
        ("/route/{device_id}", "/route/%2B1", true),
        ("/route/{device_id}", "/route/01", true),
        ("/route/{device_id}", "/route/-2147483648", true),
        ("/route/{device_id}", "/route/2147483647", true),
        (
            "/route/{device_id}",
            "/route/0?unknown=%GG&unknown=%FF&limit=bad",
            true,
        ),
        ("/route/{device_id}", "/route/2147483648", false),
        ("/route/{device_id}", "/route/-2147483649", false),
        ("/route/{device_id}", "/route/%20", false),
        ("/route/{device_id}", "/route/%FF", false),
        ("/route/{device_id}", "/route/%EF%BC%91", false),
        ("/route/{device_id}", &long, false),
        ("/route", "/route", false),
        ("/route/{device_id}/{extra}", "/route/1/second", false),
    ])
    .await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn authority_route_path_missing_arrival_and_original_quota_refuse_then_recover() -> TestResult
{
    let missing = TestRequest::get().to_http_request();
    for error in [
        ValidatedPath::<PhysicalAuthorityId>::from_request(&missing, &mut Payload::None)
            .await
            .err(),
        ValidatedPath::<i32>::from_request(&missing, &mut Payload::None)
            .await
            .err(),
    ] {
        let error = error.ok_or_else(|| IoError::other("missing arrival accepted"))?;
        assert_eq!(
            error.as_response_error().status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    drop(missing);
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let authority_request = matched_request(
        &owner,
        "/authority/{id}",
        "/authority/550e8400-e29b-41d4-a716-446655440000",
    )
    .await?;
    let route_request = matched_request(&owner, "/route/{device_id}", "/route/-1").await?;
    let pressure = occupy(&original)?;
    for error in [
        ValidatedPath::<PhysicalAuthorityId>::from_request(&authority_request, &mut Payload::None)
            .await
            .err(),
        ValidatedPath::<i32>::from_request(&route_request, &mut Payload::None)
            .await
            .err(),
    ] {
        let error = error.ok_or_else(|| IoError::other("full receiving domain accepted path"))?;
        assert_eq!(
            error.as_response_error().status_code(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    drop(pressure);
    let authority =
        ValidatedPath::<PhysicalAuthorityId>::from_request(&authority_request, &mut Payload::None)
            .await?
            .into_inner();
    assert_eq!(authority.storage_credit().bytes(), 0);
    let route = ValidatedPath::<i32>::from_request(&route_request, &mut Payload::None)
        .await?
        .into_inner();
    assert_eq!(*route, -1);
    assert_eq!(route.storage_credit().bytes(), 0);
    drop(route);
    let body = bytes(
        authority
            .map(|id| Ok::<_, WebError>(WebResponse::ok(id)))
            .retain_response()
            .respond_to(&authority_request)
            .into_body(),
    )?;
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?["data"],
        "550e8400-e29b-41d4-a716-446655440000"
    );
    drop(authority_request);
    drop(route_request);
    let last = body.clone();
    let held = original.used_bytes();
    assert!(held > baseline);
    drop(body);
    assert_eq!(original.used_bytes(), held);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

fn authority_value(receiving: &DataLease) -> TestResult<ControlAuthority> {
    let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 123_456_789)
        .ok_or_else(|| IoError::other("authority timestamp fixture"))?;
    Ok(ControlAuthority {
        authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(1))?,
        label: receiving.format(format_args!("Authority \"label\" 界\n"))?,
        state: ControlVerificationState::Unverified,
        revision: i64::MAX.try_into()?,
        created_at: now,
        updated_at: now,
    })
}

/// Only plain DTO construction: no route proposal or verification is performed.
fn route_value(receiving: &DataLease, verified: bool) -> TestResult<ControlRouteBinding> {
    let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 123_456_789)
        .ok_or_else(|| IoError::other("route timestamp fixture"))?;
    receiving.grow(2 * size_of::<Value>())?;
    let mut snapshot = Vec::new();
    snapshot.try_reserve_exact(2)?;
    if snapshot.capacity() != 2 {
        return Err(IoError::other("route snapshot fixture capacity").into());
    }
    snapshot.push(Value::String(
        receiving.format(format_args!("Native snapshot 界"))?,
    ));
    snapshot.push(Value::from(u64::MAX));
    Ok(ControlRouteBinding {
        authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(1))?,
        channel_id: 11.try_into()?,
        device_id: 12.try_into()?,
        revision: i64::MAX.try_into()?,
        authority_revision: verified.then_some(i64::MAX.try_into()?),
        state: if verified {
            ControlVerificationState::Verified
        } else {
            ControlVerificationState::Unverified
        },
        route_snapshot: Value::Array(snapshot),
        configuration_fingerprint: format!("{:064x}", 17).parse()?,
        verified_by: verified
            .then(|| receiving.format(format_args!("user:17")))
            .transpose()?,
        verified_at: verified.then_some(now),
        verification_evidence: verified
            .then(|| receiving.format(format_args!("Observed \"evidence\"\n")))
            .transpose()?
            .map(Value::String),
        updated_at: now,
    })
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn authority_complete_wire_missing_text_and_last_body_alias_keep_original_receipt(
) -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = TestRequest::get().to_http_request();
    let input = receiving(&owner)?;
    let value = authority_value(input.storage_credit())?;
    let expected = serde_json::to_vec(&WebResponse::ok(&value))?;
    assert_eq!(input.storage_credit().bytes(), value.label.capacity());
    let response = input
        .map(|()| Ok::<_, WebError>(WebResponse::ok(value)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    assert_eq!(body.as_ref(), expected);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?["data"]["revision"],
        "9223372036854775807"
    );
    let last = body.clone();
    let held = original.used_bytes();
    drop(body);
    assert!(held > baseline);
    assert_eq!(original.used_bytes(), held);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);
    let input = receiving(&owner)?;
    let actual = input
        .storage_credit()
        .format(format_args!("Physical authority"))?;
    let expected = input
        .context()
        .map(|()| {
            Err::<WebResponse<ControlAuthority>, _>(WebError::NotFound("Physical authority".into()))
        })
        .retain_response()
        .respond_to(&request);
    let expected = outcome(expected)?;
    let actual = input
        .map(|()| Err::<WebResponse<ControlAuthority>, _>(WebError::NotFound(actual)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(actual.status(), StatusCode::NOT_FOUND);
    assert_eq!(outcome(actual)?, expected);
    drop(expected);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn route_complete_optional_and_null_wire_survive_output_quota_and_last_alias() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = TestRequest::get().to_http_request();
    for verified in [false, true] {
        let input = receiving(&owner)?;
        let value = route_value(input.storage_credit(), verified)?;
        let expected = serde_json::to_vec(&WebResponse::ok(Some(&value)))?;
        let body = bytes(
            input
                .map(|()| Ok::<_, WebError>(WebResponse::ok(Some(value))))
                .retain_response()
                .respond_to(&request)
                .into_body(),
        )?;
        assert_eq!(body.as_ref(), expected);
        let decoded: Value = serde_json::from_slice(&body)?;
        assert_eq!(decoded["data"]["revision"], "9223372036854775807");
        assert_eq!(
            decoded["data"]["authorityRevision"],
            if verified {
                Value::String("9223372036854775807".into())
            } else {
                Value::Null
            }
        );
        let last = body.clone();
        let held = original.used_bytes();
        drop(body);
        assert!(held > baseline);
        assert_eq!(original.used_bytes(), held);
        drop(last);
        assert_eq!(original.used_bytes(), baseline);
    }
    let input = receiving(&owner)?;
    let response = input
        .map(|()| Ok::<_, WebError>(WebResponse::ok(None::<ControlRouteBinding>)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    assert_eq!(serde_json::from_slice::<Value>(&body)?["data"], Value::Null);
    drop(body);
    let input = receiving(&owner)?;
    let value = route_value(input.storage_credit(), true)?;
    let reply = input.map(|()| Ok::<_, WebError>(WebResponse::ok(Some(value))));
    let pressure = occupy(&original)?;
    let refused = reply.retain_response().respond_to(&request);
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(refused);
    drop(pressure);
    let input = receiving(&owner)?;
    let value = route_value(input.storage_credit(), true)?;
    let recovered = input
        .map(|()| Ok::<_, WebError>(WebResponse::ok(Some(value))))
        .retain_response()
        .respond_to(&request);
    assert_eq!(recovered.status(), StatusCode::OK);
    drop(recovered);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn received_error_categories_and_connection_failure_keep_original_wire_and_quota(
) -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = TestRequest::get().to_http_request();
    for (database, message, status) in [
        (
            true,
            "unexpected value for ControlVerificationState enum: invalid",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            false,
            "zero persisted control counter",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            false,
            "negative persisted control counter",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let input = receiving(&owner)?;
        let old = if database {
            ControlError::Database(DbErr::Type(message.into()))
        } else {
            ControlError::InvalidInput(message.into())
        };
        let expected = input
            .context()
            .map(|()| Err::<WebResponse<ControlAuthority>, _>(WebError::from(NGError::from(old))))
            .retain_response()
            .respond_to(&request);
        let expected = outcome(expected)?;
        let text = input.storage_credit().format(format_args!("{message}"))?;
        let received = if database {
            ControlError::Database(DbErr::Type(text))
        } else {
            ControlError::InvalidInput(text)
        };
        let projected = received.into_received_error(input.storage_credit());
        let response = input
            .map(|()| Err::<WebResponse<ControlAuthority>, _>(WebError::from(projected)))
            .retain_response()
            .respond_to(&request);
        assert_eq!(response.status(), status);
        assert_eq!(outcome(response)?, expected);
        drop(expected);
    }
    let input = receiving(&owner)?;
    let pressure = occupy(&original)?;
    let projected = ControlError::Binding(ControlBindingError::InvalidAuthority)
        .into_received_error(input.storage_credit());
    assert!(matches!(projected, NGError::DataAdmission));
    drop(pressure);
    let projected = ControlError::Binding(ControlBindingError::InvalidAuthority)
        .into_received_error(input.storage_credit());
    let response = input
        .map(|()| Err::<WebResponse<ControlAuthority>, _>(WebError::from(projected)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    drop(response);
    // The real handlers check their original readiness before using the installed reader.
    // Keep the direct storage error category at that boundary.
    let input = receiving(&owner)?;
    let response = input
        .map(|()| {
            Err::<WebResponse<ControlAuthority>, WebError>(StorageError::StorageUnavailable.into())
        })
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = bytes(response.into_body())?;
    let wire: Value = serde_json::from_slice(&body)?;
    assert_eq!(wire["error"], "Storage Error");
    assert_eq!(
        wire["message"],
        WebError::StorageError(StorageError::StorageUnavailable).to_string()
    );
    drop(body);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
