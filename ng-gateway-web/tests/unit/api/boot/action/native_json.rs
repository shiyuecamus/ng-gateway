//! Native SQLx Json<Parameters> remains the grammar and first-error oracle.
//! No Value normalization, driver conversion, Action execution, or Gateway occurs.

use super::super::receiver;
use super::{
    baseline,
    fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult},
};
use crate::ingress::{input_error, owner::Owner};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use ng_gateway_error::{storage::StorageError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::action::ActionInfo,
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::action::read::ActionSnapshot;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use sea_orm::{sqlx, DatabaseConnection, DbErr, RuntimeErr};
use serde_json::Value;
use std::{io, mem::discriminant};

type Reply = RequestInput<WebResult<WebResponse<ActionInfo>>>;
const OBJECT: &str = r#"{"name":"n","key":"k","dataType":4,"required":true,"driverConfig":{}}"#;

/// Append raw test JSON without collapsing keys or parsing ignored values.
fn extra(member: &str) -> TestResult<String> {
    let prefix = OBJECT
        .strip_suffix('}')
        .ok_or("parameter fixture must be an object")?;
    Ok(format!("[{prefix},{member}}}]"))
}

async fn detail(db: &DatabaseConnection, owner: &Shared<Owner>) -> WebResult<Reply> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ActionSnapshot::detail(db.clone(), 1, input.storage_credit())
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound("ACTION".into()))?;
    Ok(receiver::receive_detail(snapshot, input))
}

fn inner_error(reply: &Reply) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid Parameters were accepted").into()),
    }
}

fn database_error(reply: &Reply) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(StorageError::DBError(error)) => Ok(error),
        other => {
            Err(io::Error::other(format!("native database error changed class: {other}")).into())
        }
    }
}

/// Inspect the actual native error, retaining its category and complete source position.
fn json_error(error: &DbErr) -> TestResult<&serde_json::Error> {
    if let DbErr::Query(RuntimeErr::SqlxError(error)) = error {
        if let sqlx::Error::ColumnDecode { source, .. } = error.as_ref() {
            return source.downcast_ref::<serde_json::Error>().ok_or_else(|| {
                io::Error::other("ColumnDecode source was not serde_json::Error").into()
            });
        }
    }
    Err(io::Error::other(format!("not the native typed JSON column error: {error}")).into())
}

fn same_error(actual: &DbErr, expected: &DbErr) -> TestResult {
    assert_eq!(discriminant(actual), discriminant(expected));
    assert_eq!(actual.to_string(), expected.to_string());
    let actual = json_error(actual)?;
    let expected = json_error(expected)?;
    assert_eq!(actual.classify(), expected.classify());
    assert_eq!(
        (actual.line(), actual.column()),
        (expected.line(), expected.column())
    );
    assert!(actual.line() > 0 && actual.column() > 0);
    Ok(())
}

async fn compare(
    fixture: &Fixture,
    owner: &Shared<Owner>,
    label: &str,
    raw: &str,
    succeeds: bool,
) -> TestResult {
    let original = owner.allocation_budget().clone();
    let baseline_credit = original.used_bytes();
    fixture.json(raw).await?;
    let expected = baseline::one(&fixture.db).await?;
    assert_eq!(expected.is_ok(), succeeds, "native oracle: {label}");
    let reply = detail(&fixture.db, owner).await?;
    match expected {
        Ok(expected) => {
            let actual = match &*reply {
                Ok(response) => response.data.as_ref().ok_or("ActionInfo data missing")?,
                Err(error) => return Err(io::Error::other(format!("{label}: {error}")).into()),
            };
            assert_eq!(
                serde_json::to_value(actual)?,
                serde_json::to_value(expected)?,
                "{label}"
            );
        }
        Err(expected) => {
            same_error(database_error(&reply)?, &expected)?;
            assert_eq!(
                inner_error(&reply)?.status_code(),
                StatusCode::INTERNAL_SERVER_ERROR
            );
        }
    }
    drop(reply);
    assert_eq!(original.used_bytes(), baseline_credit, "{label}");
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn parameters_keep_native_known_duplicates_types_optional_values_and_struct_sequences(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, "native typed JSON")).await?;
    // All twelve recognized fields reject a repeated member, including repeated
    // null Option values. This is typed serde, unlike Value's last-key behavior.
    let fields = [
        ("name", r#""n""#),
        ("key", r#""k""#),
        ("dataType", "4"),
        ("required", "true"),
        ("defaultValue", "null"),
        ("maxValue", "null"),
        ("minValue", "null"),
        ("transformDataType", "null"),
        ("transformScale", "null"),
        ("transformOffset", "null"),
        ("transformNegate", "false"),
        ("driverConfig", "{}"),
    ];
    let body = fields
        .iter()
        .map(|(key, value)| format!("\"{key}\":{value}"))
        .collect::<Vec<_>>()
        .join(",");
    for (key, value) in fields {
        let raw = format!("\n  [{{{body},\"{key}\":{value}}}] ");
        compare(&fixture, &owner, key, &raw, false).await?;
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("duplicate known field accepted")?;
        assert!(json_error(&expected)?
            .to_string()
            .contains(&format!("duplicate field `{key}`")));
    }
    let cases = [
        (
            "missing Option values and defaulted false",
            format!("[{OBJECT}]"),
            true,
        ),
        ("explicit optional nulls", format!("[{{{body}}}]"), true),
        (
            "transformNegate explicit null is not false",
            extra(r#""transformNegate":null"#)?,
            false,
        ),
        (
            "required explicit null is invalid",
            format!("[{}]", OBJECT.replace("true", "null")),
            false,
        ),
        (
            "driverConfig required presence",
            r#"[{"name":"n","key":"k","dataType":4,"required":true}]"#.into(),
            false,
        ),
        // Info decoding deliberately accepts every JSON Value shape here. It
        // must not introduce the Modbus runtime's MemoryConfig validation.
        (
            "driverConfig JSON null remains a Value",
            format!("[{}]", OBJECT.replace("{}", "null")),
            true,
        ),
        (
            "driverConfig scalar remains a Value",
            format!("[{}]", OBJECT.replace("{}", "17")),
            true,
        ),
        (
            "DataType string is not repr integer",
            format!("[{}]", OBJECT.replace(":4", ":\"4\"")),
            false,
        ),
        (
            "DataType unknown discriminant",
            format!("[{}]", OBJECT.replace(":4", ":15")),
            false,
        ),
        (
            "DataType exceeds repr i16",
            format!("[{}]", OBJECT.replace(":4", ":32768")),
            false,
        ),
        (
            "optional transform type retains enum validation",
            extra(r#""transformDataType":15"#)?,
            false,
        ),
        (
            "optional numeric field retains its native type",
            extra(r#""maxValue":"not numeric""#)?,
            false,
        ),
        (
            "native struct sequence",
            r#"[["n","k",4,true,null,null,null,null,null,null,false,{}]]"#.into(),
            true,
        ),
        (
            "compact scalar struct sequence",
            r#"[["","",0,true,0,0,0,0,0,0,true,0]]"#.into(),
            true,
        ),
        (
            "missing final required sequence member",
            r#"[["n","k",4,true,null,null,null,null,null,null,false]]"#.into(),
            false,
        ),
        (
            "extra sequence member",
            r#"[["n","k",4,true,null,null,null,null,null,null,false,{},0]]"#.into(),
            false,
        ),
        (
            "struct sequence null boolean",
            r#"[["n","k",4,true,null,null,null,null,null,null,null,{}]]"#.into(),
            false,
        ),
    ];
    for (label, raw, succeeds) in cases {
        compare(&fixture, &owner, label, &raw, succeeds).await?;
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

fn occupy(original: &ByteBudget) -> io::Result<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    Buffer::try_new(original, available, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn footprint_prepass_cannot_replace_native_ignored_values_first_errors_or_error_owners(
) -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let owner_baseline = original.used_bytes();
    let fixture = Fixture::new().await?;
    fixture
        .seed(Seed::new(1, "prepass native authority"))
        .await?;
    let deep = format!("{}0{}", "[".repeat(256), "]".repeat(256));
    let huge_ignored = extra(r#""ignored":1e9999"#)?;
    let deep_ignored = extra(&format!("\"ignored\":{deep}"))?;
    compare(
        &fixture,
        &owner,
        "unknown overflowing number is ignored",
        &huge_ignored,
        true,
    )
    .await?;
    compare(
        &fixture,
        &owner,
        "unknown deep structure is ignored",
        &deep_ignored,
        true,
    )
    .await?;
    let cases = [
        (
            "early string type outranks later scan overflow",
            format!("\n {huge_ignored}").replace(r#""name":"n""#, r#""name":false"#),
        ),
        (
            "early enum type outranks later scan depth",
            format!("\n\n {deep_ignored}").replace(r#""dataType":4"#, r#""dataType":"bad""#),
        ),
        (
            "ignored overflow before later native enum error",
            r#"[{"ignored":1e9999,"name":"n","key":"k","dataType":15,"required":true,"driverConfig":{}}]"#.to_owned(),
        ),
    ];
    for (label, raw) in cases {
        compare(&fixture, &owner, label, &raw, false).await?;
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("native first error disappeared")?;
        let expected = json_error(&expected)?;
        assert!(!expected.to_string().contains("number out of range"));
        assert!(!expected.to_string().contains("recursion limit"));
    }

    // A long native unexpected-string error exercises escaped diagnostic text,
    // full original slice coordinates, same-domain refusal, and actual wire aliases.
    let bad_type = "\u{7f}".repeat(4096);
    let raw = format!(
        "\n\n [{}]",
        OBJECT.replace(":4", &format!(":{}", serde_json::to_string(&bad_type)?))
    );
    fixture.json(&raw).await?;
    let expected = baseline::one(&fixture.db)
        .await?
        .err()
        .ok_or("long typed error was accepted")?;
    assert!(json_error(&expected)?.to_string().len() > bad_type.len());
    assert_eq!(json_error(&expected)?.line(), 3);
    let row_baseline = fixture.rows.used_bytes();
    let input = receiving(&owner)?;
    let snapshot = ActionSnapshot::detail(fixture.db.clone(), 1, input.storage_credit())
        .await?
        .ok_or("Action fixture missing")?;
    let pressure = occupy(&original)?;
    let refused = receiver::receive_detail(snapshot, input);
    assert!(matches!(&*refused, Err(WebError::TooManyRequests)));
    drop(refused);
    drop(pressure);
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    assert_eq!(original.used_bytes(), owner_baseline);

    let reply = detail(&fixture.db, &owner).await?;
    same_error(database_error(&reply)?, &expected)?;
    let diagnostic = json_error(database_error(&reply)?)?.to_string();
    assert!(reply.storage_credit().bytes() >= diagnostic.len());
    let message = inner_error(&reply)?.to_string();
    let retained = reply.context();
    assert!(original.used_bytes() > owner_baseline);
    let request = test::TestRequest::get()
        .uri("/api/action/detail/1")
        .to_http_request();
    let response = reply.respond_to(&request);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let wire = response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("native Parameters error omitted its owned body"))?;
    let json: Value = serde_json::from_slice(&wire)?;
    assert_eq!(json["message"].as_str(), Some(message.as_str()));
    drop(json);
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
    Ok(())
}
