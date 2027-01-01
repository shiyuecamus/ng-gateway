//! Original parameter and binding codecs on inert data only; no registration/Session/control workflow.
use super::{
    fixture::{Fixture, TestResult},
    typed::BindingReceiving,
};
use crate::{
    control_operation::{
        native::AuditArguments, snapshot, statement, ControlError, SqliteControlOperations,
        StoredOperation,
    },
    writer::SqliteWriter,
};
use ng_gateway_domain::domain::control::ControlCapacity;
use ng_gateway_models::control::binding::{
    ControlBinding, ControlBindingError, ControlFootprint, PhysicalAuthorityId,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{ConnectionTrait, TransactionTrait};
use std::error::Error as StdError;
use uuid::Uuid;

const GRANT_FIELDS: &str = "SELECT ? AS v0,? AS v1,? AS v2,? AS v3,? AS v4,? AS v5,? AS v6,? AS v7,? AS v8,? AS v9,? AS v10,? AS v11,? AS v12,? AS v13,? AS v14,? AS v15,? AS v16,? AS v17,? AS v18,? AS v19,? AS v20,? AS v21,? AS v22,? AS v23,? AS v24,? AS v25,? AS v26,? AS v27,? AS v28,? AS v29,? AS v30,? AS v31";

fn limits() -> ControlCapacity {
    ControlCapacity {
        max_operations: 16,
        max_bytes: 8 * 1024 * 1024,
        max_event_bytes: 4096,
        max_request_bytes: 4 * 1024 * 1024,
        max_json_depth: 64,
        max_json_nodes: 4096,
        max_footprints: 16,
        max_binding_bytes: 65536,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_binds_the_exact_immutable_proof_and_native_values() -> TestResult {
    let fixture = Fixture::new().await?;
    let original = ByteBudget::try_new(16 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    fixture
        .seed(
            7,
            "app:7",
            "metadata:界\\\"",
            "key",
            "2026-10-30T01:02:03.123456789+00:00",
        )
        .await?;
    let operation = SqliteControlOperations::new(fixture.db.clone(), SqliteWriter::read_only())
        .read_operation(Uuid::from_u128(7).try_into()?, &receiving)
        .await?
        .ok_or("missing inert operation")?;
    let transaction = fixture.db.begin().await?;
    operation
        .consume(|operation| async {
            let stored = StoredOperation {
                operation,
                max_events: 19,
                max_event_bytes: 4096,
                remaining_bytes: 123456,
                max_json_depth: 64,
                max_json_nodes: 4096,
                max_request_bytes: 4 * 1024 * 1024,
            };
            let settings = limits();
            let operation = &stored.operation;
            let target = snapshot::encode(
                &operation.target_snapshot,
                &(&settings).into(),
                receiving.budget(),
            )?
            .0;
            // The original SeaORM values vector is an independent native wire oracle.
            let values = vec![
                operation.operation_id.to_string().into(),
                operation.principal.clone().into(),
                operation.scope.clone().into(),
                operation.idempotency_key.as_ref().into(),
                operation.client_request.text().to_string().into(),
                operation.fingerprint.to_string().into(),
                target.to_string().into(),
                Option::<i64>::None.into(),
                i32::from(operation.channel_id).into(),
                i32::from(operation.device_id).into(),
                operation.binding.authority_id.to_string().into(),
                i64::from(operation.authority_binding_revision).into(),
                serde_json::to_string(&operation.binding)?.into(),
                (settings.max_footprints as i64).into(),
                (settings.max_binding_bytes as i64).into(),
                i64::from(operation.configuration_revision).into(),
                operation.binding.requires_termination.into(),
                operation.binding.requires_release.into(),
                operation.deadline.to_rfc3339().into(),
                operation.state.to_string().into(),
                Option::<String>::None.into(),
                0i32.into(),
                0i32.into(),
                (stored.max_events as i64).into(),
                (settings.max_event_bytes as i64).into(),
                (settings.max_json_depth as i64).into(),
                (settings.max_json_nodes as i64).into(),
                (settings.max_request_bytes as i64).into(),
                137_i64.into(),
                (stored.remaining_bytes as i64).into(),
                operation.created_at.to_rfc3339().into(),
                operation.updated_at.to_rfc3339().into(),
            ];
            let expected = transaction
                .query_one_raw(statement(GRANT_FIELDS, values))
                .await?
                .ok_or("legacy SELECT row")?;
            let arguments =
                AuditArguments::registration(&stored, target, &settings, 137, &receiving)?;
            let actual = arguments
                .one(&transaction, GRANT_FIELDS)
                .await?
                .ok_or("received SELECT row")?;
            for index in [0, 1, 2, 3, 4, 5, 6, 10, 12, 18, 19, 30, 31] {
                let column = format!("v{index}");
                assert_eq!(
                    actual.try_get::<String>("", &column)?,
                    expected.try_get::<String>("", &column)?
                );
            }
            for index in [
                8, 9, 11, 13, 14, 15, 16, 17, 21, 22, 23, 24, 25, 26, 27, 28, 29,
            ] {
                let column = format!("v{index}");
                assert_eq!(
                    actual.try_get::<i64>("", &column)?,
                    expected.try_get::<i64>("", &column)?
                );
            }
            assert_eq!(actual.try_get::<Option<i64>>("", "v7")?, None);
            assert_eq!(expected.try_get::<Option<i64>>("", "v7")?, None);
            assert_eq!(actual.try_get::<Option<String>>("", "v20")?, None);
            assert_eq!(expected.try_get::<Option<String>>("", "v20")?, None);
            assert_eq!(receiving.bytes(), 0);
            drop(actual);
            drop(expected);
            // Constructor refusal must release partial native data and recover in the same domain.
            let stable = original.used_bytes();
            let mut refused = false;
            let mut accepted = false;
            for available in [0usize, 128, 512, 4096] {
                let target = snapshot::encode(
                    &stored.operation.target_snapshot,
                    &(&settings).into(),
                    receiving.budget(),
                )?
                .0;
                let remaining = original
                    .limit()
                    .checked_sub(original.used_bytes())
                    .ok_or("remaining quota")?;
                let pressure = original
                    .reserve(remaining.saturating_sub(available))
                    .ok_or("partial parameter pressure")?;
                match AuditArguments::registration(&stored, target, &settings, 137, &receiving) {
                    Ok(arguments) => {
                        accepted = true;
                        drop(arguments);
                    }
                    Err(ControlError::ReceivingCapacity) => refused = true,
                    Err(error) => return Err(error.into()),
                }
                drop(pressure);
                assert_eq!(receiving.bytes(), 0);
                assert_eq!(original.used_bytes(), stable);
            }
            assert!(refused && accepted);
            transaction.rollback().await?;
            Ok::<(), Box<dyn StdError + Send + Sync>>(())
        })
        .await?;
    drop(receiving);
    fixture.close().await?;
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}

#[test]
fn binding_copy_normalization_keeps_native_first_errors_and_temporary_ownership() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let sources = [
        vec![],
        vec![ControlFootprint::WholeAuthority],
        vec![ControlFootprint::Object {
            space: "object".into(),
            key: "界\\\"".into(),
        }],
        vec![
            ControlFootprint::Range {
                space: "register".into(),
                start: 2,
                end_exclusive: 5,
            },
            ControlFootprint::Range {
                space: "register".into(),
                start: 1,
                end_exclusive: 3,
            },
        ],
        vec![ControlFootprint::Object {
            space: "bad space ".into(),
            key: "object".into(),
        }],
    ];
    for footprints in sources {
        let binding = ControlBinding {
            authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(1))?,
            footprints,
            requires_termination: true,
            requires_release: true,
        };
        for (count, bytes) in [(0, 0), (16, 1), (16, 65536)] {
            let expected = binding.clone().normalize(count, bytes);
            let mut output = ByteLease::new(original.clone());
            let actual = BindingReceiving::copy(&binding, count, bytes, &receiving)
                .and_then(|copy| copy.normalize(count, bytes, &mut output));
            match (expected, actual) {
                (Ok(expected), Ok(actual)) => {
                    assert_eq!(actual, expected);
                    drop(actual);
                }
                (Err(expected), Err(ControlError::Binding(actual))) => assert_eq!(expected, actual),
                _ => return Err("binding normalization changed native result".into()),
            }
            drop(output);
            assert_eq!(original.used_bytes(), stable);
        }
    }
    let binding = ControlBinding {
        authority_id: PhysicalAuthorityId::try_from(Uuid::from_u128(1))?,
        footprints: vec![ControlFootprint::Object {
            space: "object".into(),
            key: "z".repeat(8192),
        }],
        requires_termination: false,
        requires_release: false,
    };
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure")?;
    assert!(matches!(
        BindingReceiving::copy(&binding, 0, 65536, &receiving),
        Err(ControlError::Binding(ControlBindingError::InvalidLimits))
    ));
    assert!(matches!(
        BindingReceiving::copy(&binding, 16, 1, &receiving),
        Err(ControlError::Binding(
            ControlBindingError::ByteLimitExceeded
        ))
    ));

    assert!(matches!(
        BindingReceiving::copy(&binding, 16, 65536, &receiving),
        Err(ControlError::ReceivingCapacity)
    ));
    drop(pressure);
    let mut output = ByteLease::new(original.clone());
    let value = BindingReceiving::copy(&binding, 16, 65536, &receiving)?.normalize(
        16,
        65536,
        &mut output,
    )?;
    assert_eq!(value, binding);
    assert_eq!(receiving.bytes(), 0);
    drop(value);
    drop(output);
    drop(receiving);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}
