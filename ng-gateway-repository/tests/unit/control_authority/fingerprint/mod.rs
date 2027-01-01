//! Only the private metadata fingerprint is called. No route, authority,
//! registration, control, Session, allocator-failure or physical-send path runs.
#[path = "../fingerprint_baseline.rs"]
mod baseline;
#[path = "../database.rs"]
mod fixture;

use super::{fingerprint::configuration_fingerprint, JsonLimits};
use crate::control_operation::ControlError;
use fixture::{without_boot, Fixture, TestResult, CHECKSUM};
use ng_gateway_domain::{domain::control::ControlCapacity, settings::ControlSettings};
use ng_gateway_models::identity::RouteConfigurationFingerprint;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT;
use sea_orm::TransactionTrait;
use sha2::{Digest, Sha256};
use std::mem::discriminant;

fn limits(max_bytes: u64) -> JsonLimits {
    let mut capacity = ControlCapacity::from(&ControlSettings::default());
    capacity.max_request_bytes = max_bytes;
    JsonLimits::from(&capacity)
}
fn budget_error(error: &ControlError) {
    assert!(
        matches!(error,ControlError::InvalidInput(reason) if reason=="engineering route configuration exceeds control request budget"),
        "unexpected fingerprint error: {error}"
    );
}
fn boot_validation_error(error: &ControlError) {
    assert!(
        matches!(error,ControlError::InvalidInput(reason) if reason=="invalid driver artifact identity: boot contract, binary size and platform must be valid"),
        "byte boundary did not reach original artifact validation: {error}"
    );
}

#[tokio::test]
async fn oversized_boot_contract_is_rejected_before_malformed_configuration_decode() -> TestResult {
    let fixture = Fixture::new().await?;
    let receiving = fixture.receiving()?;
    let channel = "{";
    let device = "{}";
    let bound = without_boot(channel, device)?
        .checked_add(u64::try_from(SDK_BOOT_CONTRACT.len())?)
        .ok_or("fixture limit overflow")?;
    fixture.project(&"x".repeat(64), channel, device).await?;
    let transaction = fixture.db.begin().await?;
    let error = configuration_fingerprint(
        &transaction,
        1.try_into()?,
        7.try_into()?,
        &limits(bound),
        &receiving,
    )
    .await
    .err()
    .ok_or("oversize boot metadata passed")?;
    budget_error(&error);
    drop(error);
    transaction.rollback().await?;
    // The same limit and malformed JSON reach the old Encoding error when only
    // the boot identity is restored, proving the original precheck wins first.
    fixture.project(SDK_BOOT_CONTRACT, channel, device).await?;
    let transaction = fixture.db.begin().await?;
    let error = configuration_fingerprint(
        &transaction,
        1.try_into()?,
        7.try_into()?,
        &limits(bound),
        &receiving,
    )
    .await
    .err()
    .ok_or("malformed configuration accepted")?;
    assert!(matches!(error, ControlError::Encoding(_)));
    drop(error);
    transaction.rollback().await?;
    drop(receiving);
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn boot_contract_precheck_uses_utf8_bytes_and_keeps_inclusive_threshold() -> TestResult {
    let fixture = Fixture::new().await?;
    let receiving = fixture.receiving()?;
    let boot = "界界界";
    let channel = "{}";
    let device = "{}";
    let base = without_boot(channel, device)?;
    let boundary = base
        .checked_add(u64::try_from(boot.len())?)
        .ok_or("fixture boundary overflow")?;
    fixture.project(boot, channel, device).await?;
    // A character-count implementation would allow these two insufficient byte limits.
    for bound in [base + u64::try_from(boot.chars().count())?, boundary - 1] {
        let transaction = fixture.db.begin().await?;
        let error = configuration_fingerprint(
            &transaction,
            1.try_into()?,
            7.try_into()?,
            &limits(bound),
            &receiving,
        )
        .await
        .err()
        .ok_or("UTF-8 byte limit was bypassed")?;
        budget_error(&error);
        drop(error);
        transaction.rollback().await?;
    }
    // Equality is admitted by the original strict-'>' guard. The deliberately
    // unsupported boot token then fails only its normal identity validation.
    for bound in [boundary, boundary + 1] {
        let transaction = fixture.db.begin().await?;
        let error = configuration_fingerprint(
            &transaction,
            1.try_into()?,
            7.try_into()?,
            &limits(bound),
            &receiving,
        )
        .await
        .err()
        .ok_or("invalid boot identity accepted")?;
        boot_validation_error(&error);
        drop(error);
        transaction.rollback().await?;
    }
    drop(receiving);
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn ordinary_canonical_fingerprint_is_stable_in_connection_and_transaction() -> TestResult {
    let fixture = Fixture::new().await?;
    let receiving = fixture.receiving()?;
    let limits = limits(4096);
    fixture
        .project(
            SDK_BOOT_CONTRACT,
            r#"{"b":2,"a":1}"#,
            r#"{"x":true,"slaveId":1}"#,
        )
        .await?;
    // This independent canonical literal fixes the original field set and camelCase
    // artifact keys; no route state is created or used as a fingerprint oracle.
    let canonical = format!(
        r#"{{"artifact":{{"bootContract":"{SDK_BOOT_CONTRACT}","checksum":"{CHECKSUM}","driverType":"modbus","osArch":1,"osType":2,"sdkVersion":"test-sdk","size":1,"version":"1.0.0"}},"channel":{{"a":1,"b":2}},"device":{{"slaveId":1,"x":true}},"driverId":1}}"#
    );
    let expected = hex::encode(Sha256::digest(canonical.as_bytes()));
    // Only the preserved oracle accepts a pool-level connection. The receiving
    // candidate is always called on the same actual ordinary transaction.
    assert_eq!(
        baseline::fingerprint(&fixture.db, 1, 7, &limits).await?,
        expected
    );
    let transaction = fixture.db.begin().await?;
    assert_eq!(
        configuration_fingerprint(
            &transaction,
            1.try_into()?,
            7.try_into()?,
            &limits,
            &receiving
        )
        .await?
        .to_string(),
        expected
    );
    assert_eq!(
        baseline::fingerprint(&transaction, 1, 7, &limits).await?,
        expected
    );
    transaction.rollback().await?;
    fixture
        .project(
            SDK_BOOT_CONTRACT,
            r#"{"a":0,"a":1,"b":2}"#,
            r#"{"slaveId":1,"x":true}"#,
        )
        .await?;
    let transaction = fixture.db.begin().await?;
    assert_eq!(
        configuration_fingerprint(
            &transaction,
            1.try_into()?,
            7.try_into()?,
            &limits,
            &receiving
        )
        .await?
        .to_string(),
        expected
    );
    transaction.rollback().await?;
    drop(receiving);
    fixture.close().await?;
    Ok(())
}

struct ErrorCase {
    label: &'static str,
    channel: &'static str,
    device: &'static str,
    driver_id: &'static str,
    artifact: &'static [(&'static str, &'static str)],
}
impl ErrorCase {
    const fn artifact(
        label: &'static str,
        artifact: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            label,
            channel: "'{}'",
            device: "'{}'",
            driver_id: "driver_id",
            artifact,
        }
    }
}

fn equivalent(
    label: &str,
    expected: Result<String, ControlError>,
    actual: Result<RouteConfigurationFingerprint, ControlError>,
) {
    match (expected, actual) {
        (Ok(expected), Ok(actual)) => assert_eq!(actual.to_string(), expected, "{label}"),
        (Err(expected), Err(actual)) => {
            assert_eq!(
                discriminant(&actual),
                discriminant(&expected),
                "{label}: {actual}"
            );
            assert_eq!(actual.to_string(), expected.to_string(), "{label}");
            match (&expected, &actual) {
                (ControlError::Encoding(expected), ControlError::Encoding(actual)) => {
                    assert_eq!(actual.classify(), expected.classify(), "{label}");
                    assert_eq!(
                        (actual.line(), actual.column()),
                        (expected.line(), expected.column()),
                        "{label}"
                    );
                }
                (ControlError::Database(expected), ControlError::Database(actual)) => {
                    assert_eq!(discriminant(actual), discriminant(expected), "{label}");
                }
                _ => {}
            }
        }
        (expected, actual) => panic!("{label}: original={expected:?}; receiving={actual:?}"),
    }
}

#[tokio::test]
async fn fingerprint_preserves_native_eight_field_and_sequential_first_errors() -> TestResult {
    let fixture = Fixture::new().await?;
    let cases = [
        ErrorCase {
            label: "channel NULL wins before malformed device",
            channel: "NULL",
            device: "'{'",
            driver_id: "driver_id",
            artifact: &[],
        },
        ErrorCase {
            label: "channel native text mismatch wins before device JSON",
            channel: "X'7b7d'",
            device: "'{'",
            driver_id: "driver_id",
            artifact: &[],
        },
        ErrorCase {
            label: "channel native UTF-8 precedes device JSON",
            channel: "CAST(X'FF' AS TEXT)",
            device: "'{'",
            driver_id: "driver_id",
            artifact: &[],
        },
        ErrorCase {
            label: "channel JSON precedes device JSON",
            channel: "'['",
            device: "'{'",
            driver_id: "driver_id",
            artifact: &[],
        },
        ErrorCase {
            label: "device JSON precedes driver id NULL",
            channel: "'{}'",
            device: "'{'",
            driver_id: "NULL",
            artifact: &[],
        },
        ErrorCase {
            label: "optional SQL NULL device remains JSON null",
            channel: "'{}'",
            device: "NULL",
            driver_id: "driver_id",
            artifact: &[],
        },
        ErrorCase {
            label: "JSON null device remains JSON null",
            channel: "'{}'",
            device: "'null'",
            driver_id: "driver_id",
            artifact: &[],
        },
        ErrorCase {
            label: "driver id NULL follows both configuration decodes",
            channel: "'{}'",
            device: "'{}'",
            driver_id: "NULL",
            artifact: &[],
        },
        ErrorCase {
            label: "missing artifact follows both configuration decodes",
            channel: "'{}'",
            device: "'{}'",
            driver_id: "991",
            artifact: &[],
        },
        ErrorCase::artifact(
            "late enum DbErr precedes two deferred NULLs",
            &[
                ("checksum", "NULL"),
                ("driver_type", "NULL"),
                ("os_type", "-32768"),
            ],
        ),
        ErrorCase::artifact(
            "late size DbErr precedes deferred checksum NULL",
            &[("checksum", "NULL"), ("size", "X'31'")],
        ),
        ErrorCase::artifact(
            "later String UTF-8 DbErr precedes deferred checksum NULL",
            &[("checksum", "NULL"), ("driver_type", "CAST(X'FF' AS TEXT)")],
        ),
        ErrorCase::artifact(
            "first required NULL follows all successful field decodes",
            &[("checksum", "NULL"), ("sdk_version", "NULL")],
        ),
        ErrorCase::artifact(
            "enum decoding precedes artifact validation",
            &[("checksum", "'bad'"), ("os_arch", "-32768")],
        ),
        ErrorCase::artifact(
            "checksum validation precedes driver type validation",
            &[("checksum", "'bad'"), ("driver_type", "'BAD TYPE'")],
        ),
        ErrorCase::artifact(
            "driver type validation precedes version validation",
            &[("driver_type", "'BAD TYPE'"), ("version", "''")],
        ),
        ErrorCase::artifact(
            "version validation precedes boot contract",
            &[
                ("sdk_version", "'bad version'"),
                ("boot_contract", "'bad boot'"),
            ],
        ),
        ErrorCase::artifact(
            "size participates in final identity validation",
            &[("size", "-1")],
        ),
    ];
    for case in cases {
        fixture
            .project_sql(case.channel, case.device, case.driver_id, case.artifact)
            .await?;
        let receiving = fixture.receiving()?;
        let transaction = fixture.db.begin().await?;
        let expected = baseline::fingerprint(&transaction, 1, 7, &limits(16 * 1024)).await;
        let actual = configuration_fingerprint(
            &transaction,
            1.try_into()?,
            7.try_into()?,
            &limits(16 * 1024),
            &receiving,
        )
        .await;
        equivalent(case.label, expected, actual);
        transaction.rollback().await?;
        drop(receiving);
        assert_eq!(fixture.original.used_bytes(), ByteBudget::control_bytes()?);
    }
    fixture.project(SDK_BOOT_CONTRACT, "{}", "{}").await?;
    // Canonical policy failures remain after native decoding and identity validation.
    let raw = without_boot("{}", "{}")? + u64::try_from(SDK_BOOT_CONTRACT.len())?;
    let mut shallow = limits(4096);
    shallow.max_depth = 1;
    let mut small_work = limits(4096);
    small_work.max_nodes = 1;
    for limit in [limits(raw), shallow, small_work] {
        let receiving = fixture.receiving()?;
        let transaction = fixture.db.begin().await?;
        let expected = baseline::fingerprint(&transaction, 1, 7, &limit).await;
        assert!(matches!(expected, Err(ControlError::InvalidInput(_))));
        equivalent(
            "canonical policy",
            expected,
            configuration_fingerprint(
                &transaction,
                1.try_into()?,
                7.try_into()?,
                &limit,
                &receiving,
            )
            .await,
        );
        transaction.rollback().await?;
        drop(receiving);
    }
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn fingerprint_original_receipt_refuses_recovers_and_retains_hex_and_error() -> TestResult {
    let fixture = Fixture::new().await?;
    let baseline = fixture.original.used_bytes();
    let receiving = fixture.receiving()?;
    assert!(receiving.is_admitted_by(&fixture.original));
    let transaction = fixture.db.begin().await?;
    let before = receiving.bytes();
    let available = fixture
        .original
        .limit()
        .checked_sub(fixture.original.used_bytes())
        .ok_or("fixture budget accounting")?;
    let pressure = fixture
        .original
        .reserve(available)
        .ok_or("fixture pressure reservation")?;
    let rejected = configuration_fingerprint(
        &transaction,
        1.try_into()?,
        7.try_into()?,
        &limits(4096),
        &receiving,
    )
    .await;
    assert!(matches!(rejected, Err(ControlError::ReceivingCapacity)));
    assert_eq!(receiving.bytes(), before);
    drop(pressure);
    // The same transaction and original receipt recover; there is no new domain.
    let digest = configuration_fingerprint(
        &transaction,
        1.try_into()?,
        7.try_into()?,
        &limits(4096),
        &receiving,
    )
    .await?;
    assert_eq!(size_of_val(&digest), 32);
    let rendered = digest.to_string();
    assert_eq!(rendered.len(), 64);
    assert!(rendered
        .bytes()
        .all(|value| value.is_ascii_digit() || (b'a'..=b'f').contains(&value)));
    assert_eq!(digest, rendered.parse()?);
    assert_eq!(receiving.bytes(), before);
    transaction.rollback().await?;
    let alias = receiving.clone();
    let last = alias.clone();
    drop(receiving);
    drop(alias);
    assert!(last.is_admitted_by(&fixture.original));
    assert_eq!(last.bytes(), before);
    assert!(fixture.original.used_bytes() > baseline);
    drop(last);
    // The fixed digest is still usable after every receiving allocation retires.
    assert_eq!(digest.to_string(), rendered);
    assert_eq!(fixture.original.used_bytes(), baseline);

    fixture.project("unsupported-boot", "{}", "{}").await?;
    let receiving = fixture.receiving()?;
    let transaction = fixture.db.begin().await?;
    let error = configuration_fingerprint(
        &transaction,
        1.try_into()?,
        7.try_into()?,
        &limits(4096),
        &receiving,
    )
    .await
    .err()
    .ok_or("invalid boot metadata accepted")?;
    boot_validation_error(&error);
    let capacity = match &error {
        ControlError::InvalidInput(text) => text.capacity(),
        _ => return Err("expected original owned validation text".into()),
    };
    assert!(capacity > 0);
    assert!(receiving.bytes() >= capacity);
    transaction.rollback().await?;
    let alias = receiving.clone();
    let last = alias.clone();
    drop(receiving);
    drop(alias);
    assert!(last.bytes() >= capacity);
    assert!(fixture.original.used_bytes() >= baseline + capacity);
    boot_validation_error(&error);
    drop(error);
    drop(last);
    assert_eq!(fixture.original.used_bytes(), baseline);
    fixture.close().await?;
    Ok(())
}
