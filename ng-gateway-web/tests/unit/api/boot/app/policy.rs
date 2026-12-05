//! Real SQLite policy projections preserve the former Value-to-typed boundary.
//! These tests do not activate providers or qualify a certificate/Session path.

use super::{
    super::receiver,
    baseline,
    fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult, VALID_QUEUE_JSON},
};
use crate::{
    api::boot::app::receiver::Received as ReceiverReceived,
    ingress::{input_error, owner::Owner},
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use ng_gateway_domain::{domain::app::AppInfo, ports::app_read::AppRead, web::input::RequestInput};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite::database_cause;
use sea_orm::DbErr;
use serde_json::Value;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::discriminant,
};
use test::TestRequest;

type Received = RequestInput<WebResult<AppInfo>>;

async fn receive(fixture: &Fixture, owner: &Shared<Owner>) -> WebResult<Received> {
    let input = receiving(owner).map_err(input_error)?;
    let received = fixture
        .read_rows(AppRead::Detail(1), &input, |rows| {
            ReceiverReceived::from_snapshot(rows, input.context(), false)
        })
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound("NORTHWARD_APP".into()))?;
    Ok(receiver::receive_metadata(received))
}

fn error(reply: &Received) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("policy projection unexpectedly succeeded").into()),
    }
}

fn database_error(reply: &Received) -> TestResult<&DbErr> {
    match error(reply)? {
        WebError::StorageError(error) => database_cause(error)
            .ok_or_else(|| IoError::other(format!("wrong native database cause: {error}")).into()),
        other => Err(IoError::other(format!("wrong policy error class: {other}")).into()),
    }
}

fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::InvalidInput))?;
    Buffer::try_new(original, available, |_| 0)
}

/// Append a trusted test member without normalizing duplicate JSON keys.
fn extra_queue(member: &str) -> TestResult<String> {
    let prefix = VALID_QUEUE_JSON
        .strip_suffix('}')
        .ok_or("canonical test queue must be a JSON object")?;
    Ok(format!("{prefix},{member}}}"))
}

#[derive(Clone, Copy)]
enum Outcome {
    Success,
    Json,
    Type,
}

struct Case {
    label: &'static str,
    retry: String,
    queue: String,
    expected: Outcome,
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn policy_value_roundtrip_keeps_duplicates_unknown_fields_arrays_and_error_order(
) -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let owner_baseline = original.used_bytes();
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, "policy semantics")).await?;
    let legacy_queue_fields = "1000,0,1000,true,1000,300000,10000,33554432,16,262144,30000,1000";
    let queue_fields = format!("{legacy_queue_fields},64,33554432,16");
    let cases = [
        Case {
            label: "retry duplicate keeps last valid value",
            retry: r#"{"initialIntervalMs":0,"initialIntervalMs":1000}"#.into(),
            queue: VALID_QUEUE_JSON.into(),
            expected: Outcome::Success,
        },
        Case {
            label: "retry duplicate keeps last invalid value",
            retry: r#"{"initialIntervalMs":1000,"initialIntervalMs":0}"#.into(),
            queue: VALID_QUEUE_JSON.into(),
            expected: Outcome::Type,
        },
        Case {
            label: "queue duplicate keeps last valid value",
            retry: "{}".into(),
            queue: extra_queue(r#""latestCapacity":0,"latestCapacity":10000"#)?,
            expected: Outcome::Success,
        },
        Case {
            label: "queue duplicate keeps last invalid value",
            retry: "{}".into(),
            queue: extra_queue(r#""latestCapacity":0"#)?,
            expected: Outcome::Type,
        },
        Case {
            label: "retry rejects unknown field",
            retry: r#"{"unexpectedRetryField":7}"#.into(),
            queue: VALID_QUEUE_JSON.into(),
            expected: Outcome::Json,
        },
        Case {
            label: "queue accepts unknown field",
            retry: "{}".into(),
            queue: extra_queue(r#""unexpectedQueueField":{"payload":[1,2]}"#)?,
            expected: Outcome::Success,
        },
        Case {
            label: "retry accepts native struct sequence",
            retry: "[null,1000,30000,0.2,2.0,null]".into(),
            queue: VALID_QUEUE_JSON.into(),
            expected: Outcome::Success,
        },
        Case {
            label: "retry rejects excess sequence element",
            retry: "[null,1000,30000,0.2,2.0,null,0]".into(),
            queue: VALID_QUEUE_JSON.into(),
            expected: Outcome::Json,
        },
        Case {
            label: "queue accepts native struct sequence with omitted reply limits",
            retry: "{}".into(),
            queue: format!("[{legacy_queue_fields}]"),
            expected: Outcome::Success,
        },
        Case {
            label: "queue rejects absent mandatory sequence field",
            retry: "{}".into(),
            queue: "[1000,0,1000,true,1000,300000]".into(),
            expected: Outcome::Json,
        },
        Case {
            label: "queue validates an explicit reply capacity in the sequence",
            retry: "{}".into(),
            queue: format!("[{legacy_queue_fields},0]"),
            expected: Outcome::Type,
        },
        Case {
            label: "queue accepts native struct sequence with all reply limits",
            retry: "{}".into(),
            queue: format!("[{queue_fields}]"),
            expected: Outcome::Success,
        },
        Case {
            label: "queue rejects excess sequence element",
            retry: "{}".into(),
            queue: format!("[{queue_fields},0]"),
            expected: Outcome::Json,
        },
        // The old decoder finishes both typed conversions before either validate.
        Case {
            label: "queue decode fails before retry validation",
            retry: r#"{"initialIntervalMs":0}"#.into(),
            queue: extra_queue(r#""latestCapacity":"bad-queue-capacity""#)?,
            expected: Outcome::Json,
        },
    ];
    for case in cases {
        fixture.policies(&case.retry, &case.queue).await?;
        let expected = baseline::one(&fixture.db).await?;
        let received = receive(&fixture, &owner).await?;
        match expected {
            Ok(expected) => {
                assert!(matches!(case.expected, Outcome::Success), "{}", case.label);
                let actual = match &*received {
                    Ok(value) => value,
                    Err(error) => {
                        return Err(IoError::other(format!("{}: {error}", case.label)).into());
                    }
                };
                assert_eq!(
                    serde_json::to_value(actual)?,
                    serde_json::to_value(expected)?,
                    "{}",
                    case.label
                );
            }
            Err(expected) => {
                match case.expected {
                    Outcome::Json => assert!(
                        matches!(expected, DbErr::Json(_)),
                        "{}: {expected}",
                        case.label
                    ),
                    Outcome::Type => assert!(
                        matches!(expected, DbErr::Type(_)),
                        "{}: {expected}",
                        case.label
                    ),
                    Outcome::Success => {
                        return Err(IoError::other(format!(
                            "{}: unexpected original error {expected}",
                            case.label
                        ))
                        .into());
                    }
                }
                let actual = database_error(&received)?;
                assert_eq!(
                    discriminant(actual),
                    discriminant(&expected),
                    "{}",
                    case.label
                );
                assert_eq!(actual.to_string(), expected.to_string(), "{}", case.label);
                assert_eq!(
                    error(&received)?.status_code(),
                    StatusCode::INTERNAL_SERVER_ERROR
                );
                if case.label == "queue decode fails before retry validation" {
                    assert!(expected.to_string().contains("bad-queue-capacity"));
                    assert!(!expected.to_string().contains("Retry intervals"));
                }
            }
        }
        drop(received);
        assert_eq!(original.used_bytes(), owner_baseline, "{}", case.label);
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn long_native_policy_diagnostics_refuse_recover_and_keep_the_final_error_body_alias(
) -> TestResult {
    // DEL expands in the native Debug diagnostic; the long unknown key instead
    // exercises serde's unknown-field diagnostic. Neither comes from a new decoder.
    let del = "\u{7f}".repeat(4096);
    let known_value = format!(
        r#"{{"initialIntervalMs":{}}}"#,
        serde_json::to_string(&del)?
    );
    let unknown_key = format!("unknown{}", "界".repeat(4096));
    let unknown_field = format!("{{{}:7}}", serde_json::to_string(&unknown_key)?);
    for (label, retry) in [
        ("known DEL value", known_value),
        ("unknown Retry key", unknown_field),
    ] {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let owner_baseline = original.used_bytes();
        let fixture = Fixture::new().await?;
        fixture.seed(Seed::new(1, "long policy diagnostic")).await?;
        fixture.policies(&retry, VALID_QUEUE_JSON).await?;
        let row_baseline = fixture.rows.used_bytes();
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("original policy unexpectedly accepted a long invalid value")?;
        let DbErr::Json(expected_text) = &expected else {
            return Err(IoError::other(format!("wrong original policy error: {expected}")).into());
        };
        assert!(expected_text.len() > 4096, "{label}");
        assert!(
            !expected_text.contains(" at line "),
            "Value-to-typed errors have no source position"
        );

        // Capture the actual native rows first, then exhaust the original Web
        // domain. This refuses receiving allocation, not the independent SQL row quota.
        let input = receiving(&owner)?;
        fixture
            .read_rows(AppRead::Detail(1), &input, |rows| -> TestResult {
                let pressure = occupy(&original)?;
                let received = ReceiverReceived::from_snapshot(rows, input.context(), false);
                let refused = receiver::receive_metadata(received);
                assert!(matches!(&*refused, Err(WebError::TooManyRequests)));
                drop(refused);
                drop(pressure);
                Ok(())
            })
            .await?
            .ok_or("policy fixture row missing")??;
        drop(input);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        assert_eq!(original.used_bytes(), owner_baseline);

        let received = receive(&fixture, &owner).await?;
        let DbErr::Json(actual_text) = database_error(&received)? else {
            return Err(IoError::other("policy error lost the native Json category").into());
        };
        assert_eq!(actual_text, expected_text, "{label}");
        // The permanent native text must remain admitted. The transient serde
        // error plus to_string peak is covered by the production proof, not by
        // pretending an after-the-fact assertion observes allocator internals.
        assert!(received.storage_credit().bytes() >= actual_text.capacity());
        let actual_message = error(&received)?.to_string();
        let retained = received.context();
        let held = original.used_bytes();
        assert!(held > owner_baseline);
        let reply = received.map(|value| value.map(WebResponse::ok));
        assert_eq!(original.used_bytes(), held);
        let request = TestRequest::get()
            .uri("/api/northward-app/detail/1")
            .to_http_request();
        let response = reply.retain_response().respond_to(&request);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let wire = response
            .into_body()
            .try_into_bytes()
            .map_err(|_| IoError::other("policy error omitted its owned body"))?;
        let value: Value = serde_json::from_slice(&wire)?;
        assert_eq!(value["message"].as_str(), Some(actual_message.as_str()));
        drop(value);
        drop(request);
        drop(retained);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        fixture.close().await?;
        let live = original.used_bytes();
        assert!(live > owner_baseline);
        let alias = wire.clone();
        let slice = wire.slice(7..31);
        let expected_slice = wire[7..31].to_vec();
        drop(wire);
        assert_eq!(original.used_bytes(), live);
        drop(alias);
        assert_eq!(original.used_bytes(), live);
        assert_eq!(&slice[..], expected_slice.as_slice());
        drop(slice);
        assert_eq!(original.used_bytes(), owner_baseline);
        owner.stop().await?;
    }
    Ok(())
}
