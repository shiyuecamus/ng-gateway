//! Differential SQLite reads and real receiving lifetimes; no control registration or protocol runs.

use super::{
    decode::Receiving,
    fixture::{Fixture, TestResult},
    *,
};
use crate::{
    control_authority::{self, SqliteControlBindings},
    writer::SqliteWriter,
};
use ng_gateway_domain::{
    error::NGError,
    ports::control_binding::ControlBindingReader,
    web::input::{RequestInput, RequestOrigin},
};
use ng_gateway_runtime::{
    admission::{output::Output, ByteBudget},
    allocation::Buffer,
};
use serde::Serialize;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    time::Instant,
};
use uuid::Uuid;

/// Create the actual original-domain receiving capability for this test caller.
fn receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}

/// Quote only explicit test data without normalizing its JSON grammar.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Occupy the actual byte domain rather than mocking an admission result.
fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let free = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, free, |_| 0)
}

/// Distinguish original wire error families before comparing their complete diagnostic text.
fn category(error: &ControlError) -> &'static str {
    match error {
        ControlError::ReceivingCapacity => "capacity",
        ControlError::Binding(_) => "binding",
        ControlError::Encoding(_) => "encoding",
        ControlError::InvalidInput(_) => "input",
        ControlError::Database(DbErr::Type(_)) => "type",
        ControlError::Database(DbErr::Query(_)) => "query",
        ControlError::Database(DbErr::Conn(_)) => "connection",
        ControlError::Database(DbErr::ConnectionAcquire(_)) => "acquire",
        _ => "other",
    }
}

/// Compare the unchanged native baseline; its expected errors are not reimplemented.
fn equivalent<T: Serialize>(
    expected: Result<T, ControlError>,
    actual: Result<T, ControlError>,
) -> TestResult {
    match (expected, actual) {
        (Ok(expected), Ok(actual)) => assert_eq!(
            serde_json::to_value(actual)?,
            serde_json::to_value(expected)?
        ),
        (Err(expected), Err(actual)) => {
            assert_eq!(category(&actual), category(&expected));
            assert_eq!(actual.to_string(), expected.to_string());
        }
        _ => return Err(IoError::other("authority/route read differs from original").into()),
    }
    Ok(())
}

/// Compare the same complete projection while the actual result owns its backing.
fn equivalent_received<T: Serialize>(
    expected: Result<Option<T>, ControlError>,
    actual: Result<Option<BackingOwner<T, ByteLease>>, ControlError>,
) -> TestResult {
    let expected = expected.and_then(|value| {
        value
            .map(serde_json::to_value)
            .transpose()
            .map_err(ControlError::from)
    });
    let actual = actual.and_then(|value| {
        value
            .map(|value| serde_json::to_value(&*value))
            .transpose()
            .map_err(ControlError::from)
    });
    equivalent(expected, actual)
}

/// Direct real-row projections cover malformed primary keys that valid lookup IDs cannot match.
async fn projection(fixture: &Fixture, authority: bool) -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let mut output = ByteLease::new(original.clone());
    if authority {
        let expected = control_authority::authority_from_row(fixture.row(true).await?);
        let row = fixture.row(true).await?;
        equivalent(
            expected,
            Receiving::new(&mut output, &receipt).authority(&row),
        )?;
    } else {
        let expected = control_authority::route_from_row(fixture.row(false).await?);
        let row = fixture.row(false).await?;
        equivalent(expected, Receiving::new(&mut output, &receipt).route(&row))?;
    }
    drop(output);
    drop(receipt);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_authority_and_route_match_original_native_fields_and_absence() -> TestResult {
    let fixture = Fixture::new().await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let receipt = receiving(&original)?;
    fixture
        .route(
            &[
                (
                    "route_snapshot",
                    "'{\"same\":1,\"same\":2,\"array\":[null,true,-1,2.5]}'",
                ),
                ("verified_by", "'人工验证'"),
                ("verified_at", "'2026-10-30T01:03:04.123+00:00'"),
                (
                    "verification_evidence",
                    "'[null,{\"wide\":18446744073709551615}]'",
                ),
                ("authority_revision", "9223372036854775807"),
            ],
            &[],
        )
        .await?;
    equivalent_received(
        ControlAuthorityRepository::get(&fixture.db, Fixture::id()?).await,
        ControlAuthorityRepository::read_authority(&fixture.db, Fixture::id()?, &receipt).await,
    )?;
    equivalent_received(
        ControlAuthorityRepository::get_route(&fixture.db, 2.try_into()?).await,
        ControlAuthorityRepository::read_route(&fixture.db, 2.try_into()?, &receipt).await,
    )?;
    let missing = Uuid::from_u128(999).try_into()?;
    assert!(
        ControlAuthorityRepository::read_authority(&fixture.db, missing, &receipt)
            .await?
            .is_none()
    );
    assert!(
        ControlAuthorityRepository::read_route(&fixture.db, 999.try_into()?, &receipt)
            .await?
            .is_none()
    );
    fixture.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projected_key_type_state_and_counter_errors_keep_original_first_error() -> TestResult {
    let fixture = Fixture::new().await?;
    let authority_cases: &[&[(&str, &str)]] = &[
        &[("authority_id", "'invalid-uuid'"), ("label", "NULL")],
        &[("authority_id", "'00000000-0000-0000-0000-000000000000'")],
        &[("authority_id", "NULL")],
        &[("label", "1"), ("state", "'bad'")],
        &[("state", "NULL"), ("revision", "0")],
        &[("state", "'notVerified'"), ("revision", "0")],
        &[("state", "123")],
        &[("revision", "0"), ("created_at", "'bad'")],
        &[("revision", "-1")],
        &[("created_at", "'not-a-date'")],
    ];
    for case in authority_cases {
        fixture.authority(case, &[]).await?;
        projection(&fixture, true).await?;
    }
    fixture.authority(&[], &[]).await?;
    let route_cases: &[&[(&str, &str)]] = &[
        &[("authority_id", "'invalid-uuid'")],
        &[("authority_id", "'00000000-0000-0000-0000-000000000000'")],
        &[
            ("device_id", "'bad-device'"),
            ("channel_id", "'bad-channel'"),
        ],
        &[("configuration_fingerprint", "'fingerprint'")],
        &[(
            "configuration_fingerprint",
            "'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'",
        )],
        &[("channel_id", "0")],
        &[("device_id", "NULL"), ("channel_id", "NULL")],
        &[("revision", "0"), ("state", "'bad'")],
        &[("authority_revision", "-1"), ("state", "'bad'")],
        &[("state", "'bad'"), ("route_snapshot", "'{'")],
        &[("state", "NULL")],
        &[
            ("route_snapshot", "'{'"),
            ("configuration_fingerprint", "NULL"),
        ],
        &[("route_snapshot", "CAST('{}' AS BLOB)")],
        &[("verified_by", "1"), ("verified_at", "'bad'")],
        &[("verified_at", "'bad'"), ("verification_evidence", "'{'")],
        &[("verification_evidence", "'{'"), ("updated_at", "'bad'")],
        &[("updated_at", "'bad'")],
    ];
    for case in route_cases {
        fixture.route(case, &[]).await?;
        projection(&fixture, false).await?;
    }
    fixture.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nullable_missing_columns_keep_native_option_and_required_columns_still_fail() -> TestResult
{
    let omissions: &[&[&str]] = &[
        &["verified_by"],
        &["verified_at"],
        &["verification_evidence"],
        &["authority_revision"],
        &[
            "verified_by",
            "verified_at",
            "verification_evidence",
            "authority_revision",
        ],
    ];
    for omitted in omissions {
        // Each schema shape gets its own prepared-statement metadata and native worker.
        let fixture = Fixture::new().await?;
        let original = ByteBudget::try_new(1024 * 1024)?;
        let receipt = receiving(&original)?;
        fixture.route(&[], omitted).await?;
        let expected = ControlAuthorityRepository::get_route(&fixture.db, 2.try_into()?)
            .await?
            .ok_or_else(|| IoError::other("native route absent"))?;
        let value = ControlAuthorityRepository::read_route(&fixture.db, 2.try_into()?, &receipt)
            .await?
            .ok_or_else(|| IoError::other("received route absent"))?;
        assert_eq!(
            serde_json::to_value(&*value)?,
            serde_json::to_value(&expected)?
        );
        assert!(
            value.verified_by.is_none()
                && value.verified_at.is_none()
                && value.verification_evidence.is_none()
                && value.authority_revision.is_none()
        );
        drop(value);
        drop(expected);
        drop(receipt);
        fixture.close().await?;
    }
    let fixture = Fixture::new().await?;
    fixture.route(&[], &["configuration_fingerprint"]).await?;
    projection(&fixture, false).await?;
    fixture.authority(&[], &["label"]).await?;
    projection(&fixture, true).await?;
    fixture.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_keeps_native_duplicate_scalar_nullable_and_diagnostic_semantics() -> TestResult {
    let fixture = Fixture::new().await?;
    for value in [
        r#"{"same":1,"same":2}"#,
        "null",
        "true",
        "[1,2,3]",
        "1e300",
        "\n  {\"broken\":]",
        r#""\ud800""#,
        "1e9999",
    ] {
        let value = quoted(value);
        fixture.route(&[("route_snapshot", &value)], &[]).await?;
        projection(&fixture, false).await?;
        fixture
            .route(&[("verification_evidence", &value)], &[])
            .await?;
        projection(&fixture, false).await?;
    }
    fixture.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn row_and_receiving_refusals_recover_and_complete_result_survives_pool_and_last_alias(
) -> TestResult {
    let fixture = Fixture::new().await?;
    let large = quoted(&format!("{{\"payload\":\"{}\"}}", "z".repeat(64 * 1024)));
    fixture
        .route(
            &[
                ("route_snapshot", &large),
                ("verification_evidence", &large),
            ],
            &[],
        )
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let rows = occupy(&fixture.rows)?;
    assert!(matches!(
        ControlAuthorityRepository::read_route(&fixture.db, 2.try_into()?, &receipt).await,
        Err(ControlError::Database(_))
    ));
    drop(rows);
    let pressure = occupy(&original)?;
    assert!(matches!(
        ControlAuthorityRepository::read_route(&fixture.db, 2.try_into()?, &receipt).await,
        Err(ControlError::ReceivingCapacity)
    ));
    drop(pressure);
    // Two earlier successful JSON graphs must retire on a later native date error;
    // they must never have been transferred to the final diagnostic receipt.
    fixture
        .route(
            &[
                ("route_snapshot", &large),
                ("verification_evidence", &large),
                ("updated_at", "'bad-date'"),
            ],
            &[],
        )
        .await?;
    let failed_receipt = receiving(&original)?;
    let error = ControlAuthorityRepository::read_route(&fixture.db, 2.try_into()?, &failed_receipt)
        .await
        .err()
        .ok_or_else(|| IoError::other("late date error unexpectedly accepted"))?;
    assert_eq!(category(&error), "query");
    assert!(failed_receipt.bytes() < 64 * 1024);
    drop(error);
    drop(failed_receipt);
    fixture
        .route(
            &[
                ("route_snapshot", &large),
                ("verification_evidence", &large),
            ],
            &[],
        )
        .await?;
    let result = ControlAuthorityRepository::read_route(&fixture.db, 2.try_into()?, &receipt)
        .await?
        .ok_or_else(|| IoError::other("route absent after recovery"))?;
    assert!(result.retained().bytes() >= 128 * 1024);
    assert_eq!(receipt.bytes(), 0);
    fixture.close().await?;
    drop(receipt);
    let owned = Shared::try_new(&original, || result)?;
    let alias = owned.clone();
    drop(owned);
    assert_eq!(
        alias.route_snapshot["payload"].as_str().map(str::len),
        Some(64 * 1024)
    );
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_active_enum_diagnostic_is_admitted_and_last_error_alias_keeps_its_credit(
) -> TestResult {
    let fixture = Fixture::new().await?;
    let bad = quoted(&format!("{}\u{7f}", "坏".repeat(8192)));
    fixture.authority(&[("state", &bad)], &[]).await?;
    let small = ByteBudget::try_new(4096)?;
    let receipt = receiving(&small)?;
    assert!(matches!(
        ControlAuthorityRepository::read_authority(&fixture.db, Fixture::id()?, &receipt).await,
        Err(ControlError::ReceivingCapacity)
    ));
    assert_eq!(receipt.bytes(), 0);
    drop(receipt);
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let expected = ControlAuthorityRepository::get(&fixture.db, Fixture::id()?)
        .await
        .err()
        .ok_or_else(|| IoError::other("native state unexpectedly accepted"))?;
    let error = ControlAuthorityRepository::read_authority(&fixture.db, Fixture::id()?, &receipt)
        .await
        .err()
        .ok_or_else(|| IoError::other("received state unexpectedly accepted"))?;
    assert_eq!(category(&error), "type");
    assert_eq!(error.to_string(), expected.to_string());
    assert!(receipt.bytes() >= 8192 * 3);
    drop(expected);
    fixture.close().await?;
    let owned = Shared::try_new(&original, || BackingOwner::new(error, receipt))?;
    let alias = owned.clone();
    drop(owned);
    assert!(alias
        .to_string()
        .contains("unexpected value for ControlVerificationState enum:"));
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[derive(Debug)]
struct BindingReadOrigin {
    original: ByteBudget,
    arrived: Instant,
}

impl RequestOrigin for BindingReadOrigin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }

    fn received_at(&self) -> Instant {
        self.arrived
    }

    fn deadline(&self) -> Option<Instant> {
        None
    }

    fn check(&self) -> StdResult<()> {
        Ok(())
    }

    fn output_owner(&self) -> StdResult<Output> {
        Err(StdErrorKind::Unsupported.into())
    }
}

/// Compare the installed reader on the same SQL rows and keep its receipt through the last alias.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_binding_reads_recover() -> TestResult {
    let fixture = Fixture::new().await?;
    let reader = SqliteControlBindings::new(fixture.db.clone(), SqliteWriter::read_only());
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let source = Shared::try_new(&original, || BindingReadOrigin {
        original: original.clone(),
        arrived: Instant::now(),
    })?
    .map(|origin| origin as &dyn RequestOrigin);
    let request = RequestInput::new(source, || Ok(((), ByteLease::new(original.clone()))))?;
    let retention = request.into_parts().retention;
    let id = Fixture::id()?;

    let pressure = occupy(&original)?;
    assert!(matches!(
        reader.read_route(2.try_into()?, &retention).await,
        Err(NGError::DataAdmission)
    ));
    drop(pressure);

    fixture
        .authority(&[("state", "'invalid-state'")], &[])
        .await?;
    let old_error = ControlAuthorityRepository::get(&fixture.db, id)
        .await
        .err()
        .ok_or("original malformed authority was accepted")?;
    let expected = old_error.into_received_error(retention.storage_credit());
    let actual = reader
        .read_authority(id, &retention)
        .await
        .err()
        .ok_or("installed malformed authority was accepted")?;
    assert!(matches!(
        (&expected, &actual),
        (NGError::Error(_), NGError::Error(_))
    ));
    assert_eq!(actual.to_string(), expected.to_string());
    drop((actual, expected));
    fixture.authority(&[], &[]).await?;

    let authority = reader
        .read_authority(id, &retention)
        .await?
        .ok_or("installed authority is missing after recovery")?;
    let route = reader
        .read_route(2.try_into()?, &retention)
        .await?
        .ok_or("installed route is missing after recovery")?;
    assert_eq!(
        serde_json::to_value(&authority)?,
        serde_json::to_value(
            ControlAuthorityRepository::get(&fixture.db, id)
                .await?
                .ok_or("original authority missing")?
        )?
    );
    assert_eq!(
        serde_json::to_value(&route)?,
        serde_json::to_value(
            ControlAuthorityRepository::get_route(&fixture.db, 2.try_into()?)
                .await?
                .ok_or("original route missing")?
        )?
    );
    assert!(reader
        .read_route(999.try_into()?, &retention)
        .await?
        .is_none());
    assert!(retention.storage_credit().bytes() > 0);
    fixture.close().await?;
    drop(reader);

    let output = retention.wrap((authority, route));
    let last_alias = output.context();
    let held = original.used_bytes();
    drop(output);
    assert_eq!(original.used_bytes(), held);
    drop(last_alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
