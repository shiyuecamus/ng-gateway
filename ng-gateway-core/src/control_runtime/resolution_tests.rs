//! Pure snapshot/ownership cases only; no resolution, Session, registration or control workflow.
use super::*;
use ng_gateway_models::{
    domain::driver::DriverArtifactIdentity,
    enums::common::{OsArch, OsType},
};
use ng_gateway_sdk::{southward::types::DataType, value::binary::BinaryValue};
use std::error::Error;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn artifact() -> DriverArtifactIdentity {
    DriverArtifactIdentity {
        checksum: "ab".repeat(32),
        driver_type: "metadata".into(),
        version: "fixture".into(),
        boot_contract: ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
        sdk_version: ng_gateway_sdk::sdk::SDK_VERSION.into(),
        os_type: OsType::Mac,
        os_arch: OsArch::Arm64,
        size: 1,
    }
}

fn same_error(expected: NGError, actual: NGError) -> TestResult {
    match (expected, actual) {
        (NGError::ResourceExhausted(a), NGError::ResourceExhausted(b))
        | (NGError::ConfigurationError(a), NGError::ConfigurationError(b)) => assert_eq!(a, b),
        (NGError::Json(a), NGError::Json(b)) => {
            assert_eq!(a.classify(), b.classify());
            assert_eq!((a.line(), a.column()), (b.line(), b.column()));
            assert_eq!(a.to_string(), b.to_string());
        }
        (a, b) => {
            return Err(format!("snapshot native category changed: {a:?} versus {b:?}").into())
        }
    }
    Ok(())
}

#[test]
fn received_point_and_action_snapshots_keep_native_float_binary_wide_and_first_errors() -> TestResult
{
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let values = [
        NGValue::Float32(0.1),
        NGValue::Float64(-0.0),
        NGValue::UInt64(u64::MAX),
        NGValue::Int128(i128::MIN),
        NGValue::String(Arc::from("界\\\"\0")),
        NGValue::Binary(BinaryValue::from(vec![0, 1, 255, 0, 7])),
        NGValue::Float64(f64::NAN),
    ];
    for value in &values {
        let point = PointSnapshot {
            point_id: 1,
            device_id: 2,
            point_key: "key",
            point_name: "point",
            device_name: "device",
            value_type: value.data_type(),
            requested_value: value,
            wire_type: value.data_type(),
            wire_value: value,
        };
        let parameters = [ParameterSnapshot {
            key: "x",
            logical_type: value.data_type(),
            logical_value: value,
            wire_type: value.data_type(),
            wire_value: value,
        }];
        let action = ActionSnapshot {
            action_id: 1,
            device_id: 2,
            action_name: "action",
            command: "command",
            parameters: &parameters,
        };
        for maximum in [0, 1, 128, 65536] {
            for (expected, actual) in [
                (
                    bounded_json(&point, maximum),
                    TargetSnapshot::receive(ControlJson::Point(&point), maximum, &receiving),
                ),
                (
                    bounded_json(&action, maximum),
                    TargetSnapshot::receive(ControlJson::Action(&action), maximum, &receiving),
                ),
            ] {
                match (expected, actual) {
                    (Ok(expected), Ok(actual)) => {
                        assert_eq!(*actual, expected);
                        drop(actual);
                    }
                    (Err(expected), Err(actual)) => same_error(expected, actual)?,
                    _ => return Err("native snapshot verdict changed".into()),
                }
            }
        }
    }
    // Native error text belongs to its original receiving token; temporary values do not accumulate.
    assert!(original.used_bytes() >= stable);
    Ok(())
}

#[test]
fn metadata_edits_keep_original_large_backing_and_exact_fields_then_transfer_once() -> TestResult {
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let value = NGValue::String(Arc::from("界".repeat(8192)));
    let point = PointSnapshot {
        point_id: 1,
        device_id: 2,
        point_key: "key",
        point_name: "point",
        device_name: "old-name",
        value_type: DataType::String,
        requested_value: &value,
        wire_type: DataType::String,
        wire_value: &value,
    };
    let artifact = artifact();
    let snapshot = TargetSnapshot::receive(ControlJson::Point(&point), 655360, &receiving)?;
    let pointer = snapshot["requestedValue"]
        .as_str()
        .ok_or("snapshot string")?
        .as_ptr();
    let mut expected = bounded_json(&point, 655360)?;
    expected["driverArtifact"] = serde_json::to_value(&artifact)?;
    expected["association"] =
        json!({"configEpoch":u64::MAX.to_string(),"sessionEpoch":0u64.to_string()});
    expected["deviceName"] = Value::String("new-name".into());
    expected["channelName"] = Value::String("channel".into());
    expected["channelId"] = Value::from(7);
    let snapshot = snapshot.enrich(
        json_copy::Source::ResolutionMetadata {
            artifact: &artifact,
            config_epoch: u64::MAX,
            session_epoch: 0,
            device_name: "new-name",
            channel_name: "channel",
            channel_id: 7,
        },
        &receiving,
    )?;
    assert_eq!(*snapshot, expected);
    assert_eq!(
        snapshot["requestedValue"]
            .as_str()
            .ok_or("retained string")?
            .as_ptr(),
        pointer
    );
    assert_eq!(receiving.bytes(), 0);
    let before = original.used_bytes();
    let actual = snapshot.transfer(&receiving)?;
    assert_eq!(original.used_bytes(), before);
    let last = receiving.clone();
    drop(receiving);
    assert_eq!(actual, expected);
    drop(actual);
    drop(last);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}

#[test]
fn snapshot_refusals_recover_and_point_handoff_rejects_reconstructed_capabilities() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let value = NGValue::Float32(0.1);
    let point = PointSnapshot {
        point_id: 1,
        device_id: 2,
        point_key: "key",
        point_name: "point",
        device_name: "device",
        value_type: DataType::Float32,
        requested_value: &value,
        wire_type: DataType::Float32,
        wire_value: &value,
    };
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure")?;
    assert!(matches!(
        TargetSnapshot::receive(ControlJson::Point(&point), 65536, &receiving),
        Err(NGError::DataAdmission)
    ));
    drop(pressure);
    for _ in 0..3 {
        let snapshot = TargetSnapshot::receive(ControlJson::Point(&point), 65536, &receiving)?;
        drop(snapshot);
        assert_eq!(original.used_bytes(), stable);
    }
    let same_domain = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    assert!(matches!(
        PointLogical::Incoming(&value)
            .into_backing(&receiving)
            .transfer(&same_domain),
        Err(DriverError::DataAdmission)
    ));
    PointLogical::Incoming(&value)
        .into_backing(&receiving)
        .transfer(&receiving)?;
    let source = json!("wire-payload");
    let logical = NGValue::receive_json_scalar(DataType::String, &source, &original)?
        .ok_or("logical value")?;
    let wire = logical.clone();
    assert!(logical.shares_backing(&wire));
    PointLogical::Received(logical)
        .into_backing(&receiving)
        .transfer(&receiving)?;
    assert!(receiving.bytes() >= 12);
    drop(wire);
    drop(same_domain);
    drop(receiving);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}
