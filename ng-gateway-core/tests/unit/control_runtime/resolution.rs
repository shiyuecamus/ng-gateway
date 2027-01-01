//! Pure snapshot/ownership cases only; no resolution, Session, registration or control workflow.
use super::{tests::bounded_json, *};
use ng_gateway_domain::{
    domain::control::target::{Format, MethodValue, RegisteredTarget, Scalar},
    domain::driver::DriverArtifactIdentity,
    enums::common::{OsArch, OsType},
};
use ng_gateway_models::{
    control::method::{Argument, Effect, Method, MethodBinding},
    value::{binary::BinaryValue, data_type::DataType},
};
use ng_gateway_sdk::sdk;
use ng_gateway_test_support::sqlite;
use serde_json::{json, Value};
use std::error::Error;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn artifact() -> DriverArtifactIdentity {
    DriverArtifactIdentity {
        checksum: "ab".repeat(32),
        driver_type: "metadata".into(),
        version: "fixture".into(),
        boot_contract: sdk::SDK_BOOT_CONTRACT.into(),
        sdk_version: sdk::SDK_VERSION.into(),
        os_type: OsType::Mac,
        os_arch: OsArch::Arm64,
        size: 1,
    }
}

fn point(value: NGValue) -> NGResult<ResolvedControlTarget> {
    Ok(ResolvedControlTarget::Point {
        point_id: 1.try_into()?,
        point_key: "key".into(),
        point_name: "point".into(),
        logical: value.clone().try_into()?,
        wire: value.try_into()?,
    })
}

#[test]
fn retained_target_charges_one_shared_payload_but_two_restored_values() -> TestResult {
    for value in [
        NGValue::String(Arc::from("界".repeat(4096))),
        NGValue::Binary(BinaryValue::from(vec![0xaa; 8192])),
    ] {
        let payload = value.retained_heap_bytes().ok_or("payload bytes")?;
        let action = ResolvedControlTarget::ParameterAction {
            action_id: 7.try_into()?,
            action_name: "action".into(),
            command: "set".into(),
            parameters: vec![Parameter {
                key: "v".into(),
                logical: value.clone().try_into()?,
                wire: value.clone().try_into()?,
            }],
        };
        for shared in [point(value.clone())?, action] {
            let mut detached = shared.clone();
            let (logical, wire) = match &mut detached {
                ResolvedControlTarget::Point { logical, wire, .. } => (&*logical, wire),
                ResolvedControlTarget::ParameterAction { parameters, .. } => {
                    let field = &mut parameters[0];
                    (&field.logical, &mut field.wire)
                }
                _ => return Err("unexpected target".into()),
            };
            assert!(logical.as_ref().shares_backing(wire.as_ref()));
            *wire = serde_json::from_slice(&serde_json::to_vec(logical)?)?;
            assert!(!logical.as_ref().shares_backing(wire.as_ref()));
            assert_eq!(shared, detached);
            assert_eq!(serde_json::to_vec(&shared)?, serde_json::to_vec(&detached)?);
            assert_eq!(
                detached.backing().ok_or("independent target")?,
                shared.backing().ok_or("shared target")? + payload
            );
        }
    }
    Ok(())
}

#[test]
fn received_point_and_action_snapshots_keep_native_float_binary_wide_and_first_errors() -> TestResult
{
    let values = [
        NGValue::Float32(0.1),
        NGValue::Float64(-0.0),
        NGValue::UInt64(u64::MAX),
        NGValue::Int128(i128::MIN),
        NGValue::String(Arc::from("界\\\"\0")),
        NGValue::Binary(BinaryValue::from(vec![0, 1, 255, 0, 7])),
    ];
    for value in &values {
        let action = ResolvedControlTarget::ParameterAction {
            action_id: 7.try_into()?,
            action_name: "action".into(),
            command: "set".into(),
            parameters: vec![Parameter {
                key: "v".into(),
                logical: value.clone().try_into()?,
                wire: value.clone().try_into()?,
            }],
        };
        assert_eq!(action.argument("v"), Some(value));
        for snapshot in [point(value.clone())?, action] {
            let wire = serde_json::to_vec(&snapshot)?;
            let len = u64::try_from(wire.len())?;
            assert_eq!(
                serde_json::from_slice::<ResolvedControlTarget>(&wire)?,
                snapshot
            );
            for maximum in [0, len - 1, len, len + 1] {
                let result = bounded_json(&snapshot, maximum);
                if maximum < len {
                    assert!(matches!(result, Err(NGError::ResourceExhausted(_))));
                } else {
                    assert_eq!(result?, serde_json::from_slice::<Value>(&wire)?);
                }
            }
        }
    }
    assert!(Scalar::try_from(NGValue::Float64(f64::NAN)).is_err());
    assert!(Scalar::try_from(NGValue::Float32(f32::INFINITY)).is_err());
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
    let mut resolution = sqlite::resolution(1, 2, "device");
    let payload = Arc::make_mut(&mut resolution);
    payload.driver_artifact = artifact();
    payload.target = point(value.clone())?;
    let ResolvedControlTarget::Point { logical, wire, .. } = &payload.target else {
        return Err("point expected".into());
    };
    assert!(value.shares_backing(logical.as_ref()));
    assert!(value.shares_backing(wire.as_ref()));
    let bytes = resolution.backing().ok_or("backing")?;
    let snapshot = RegisteredTarget {
        format: Format::Resolved,
        resolution: Arc::clone(&resolution),
        user_authorization: None,
    };
    let encoded = serde_json::to_string(&snapshot)?;
    let decoded: RegisteredTarget = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, snapshot);
    assert_eq!(receiving.bytes(), 0);
    let retained = BackingOwner::new(snapshot, original.reserve(bytes).ok_or("credit")?);
    let before = original.used_bytes();
    let actual = retained.transfer(&receiving)?;
    assert_eq!(original.used_bytes(), before);
    assert!(Arc::ptr_eq(&actual.resolution, &resolution));
    let last = receiving.clone();
    drop(receiving);
    drop(actual);
    drop(resolution);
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
    let input = json!("payload");
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure")?;
    assert!(matches!(
        PointLogical::receive(JsonScalar::new(DataType::String, &input), &original),
        Err(NGError::DataAdmission)
    ));
    drop(pressure);
    for _ in 0..3 {
        let snapshot = PointLogical::receive(JsonScalar::new(DataType::String, &input), &original)?;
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
    let logical = PointLogical::receive(JsonScalar::new(DataType::String, &source), &original)?;
    let wire = logical.value().clone();
    assert!(logical.value().shares_backing(&wire));
    logical.into_backing(&receiving).transfer(&receiving)?;
    assert!(receiving.bytes() >= 12);
    drop(wire);
    drop(same_domain);
    drop(receiving);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}

/// Only the protocol-specific shapes may retain an opaque JSON token.
#[test]
fn method_resolution_never_downgrades_invalid_scalars_to_protocol_tokens() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = DataLease::from(ByteLease::new(original.clone()));
    let mut binding = MethodBinding {
        signature: Method {
            server_uri: "urn:fixture".into(),
            object_id: "i=1".into(),
            declaration: "i=2".into(),
            method_id: "i=3".into(),
            inputs: vec![Argument {
                name: "x".into(),
                type_id: "i=10".into(),
                data_type: Some(DataType::Float32),
                value_rank: -1,
                dimensions: vec![],
                optional: true,
            }],
            outputs: vec![],
            types: vec![],
            defaults: vec![],
        },
        effect: Effect::Authority,
        output_limit: 4096,
    };
    let (wire, snapshot) = method_arguments(&binding, None, 4096, &receiving)?;
    assert!(wire.is_empty() && snapshot.is_empty());
    for rank in [-1, -2, -3] {
        binding.signature.inputs[0].value_rank = rank;
        for literal in [
            "1e-500",
            "0.10000000000000001",
            "1.00000000000000001",
            "16777217.0",
            "null",
        ] {
            let input: Value = serde_json::from_str(&format!(r#"{{"x":{literal}}}"#))?;
            assert!(
                matches!(
                    method_arguments(&binding, Some(&input), 4096, &receiving),
                    Err(NGError::ConfigurationError(_))
                ),
                "{literal} rank={rank}"
            );
        }
        let input: Value = serde_json::from_str(r#"{"x":-0.0}"#)?;
        let (_, checked) = method_arguments(&binding, Some(&input), 4096, &receiving)?;
        assert!(
            matches!(&checked[0].value,MethodValue::Scalar(v) if matches!(v.as_ref(),NGValue::Float32(n) if n.is_sign_negative()))
        );
    }
    for (ty, rank, token) in [
        (DataType::Binary, -1, "null"),
        (DataType::String, -1, "null"),
        (DataType::Float32, 1, "[0.1,-0.0]"),
        (DataType::Timestamp, -1, r#""2026-12-28T02:00:00.1234567Z""#),
    ] {
        binding.signature.inputs[0].data_type = Some(ty);
        binding.signature.inputs[0].value_rank = rank;
        let input: Value = serde_json::from_str(&format!(r#"{{"x":{token}}}"#))?;
        let (arguments, checked) = method_arguments(&binding, Some(&input), 4096, &receiving)?;
        let MethodValue::Protocol(saved) = &checked[0].value else {
            return Err("protocol argument changed representation".into());
        };
        assert!(Arc::ptr_eq(saved, &arguments[0].value));
        assert_eq!(saved.get(), token);
        let bytes = serde_json::to_vec(&checked[0].value)?;
        let readback: MethodValue = serde_json::from_slice(&bytes)?;
        assert_eq!(readback, checked[0].value);
    }
    drop(receiving);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}

#[test]
fn boolean_rpc_uses_the_declared_type_before_durable_admission() -> TestResult {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let initial = budget.used_bytes();
    for bad in [
        json!("true"),
        json!("false"),
        json!(1),
        json!(0),
        json!(null),
    ] {
        assert!(matches!(
            PointLogical::receive(JsonScalar::new(DataType::Boolean, &bad), &budget),
            Err(NGError::PointWriteRejected {
                kind: WritePointErrorKind::TypeMismatch,
                ..
            })
        ));
        assert_eq!(budget.used_bytes(), initial);
    }
    for valid in [false, true] {
        let decoded =
            PointLogical::receive(JsonScalar::new(DataType::Boolean, &json!(valid)), &budget)?;
        assert_eq!(decoded.value(), &NGValue::Boolean(valid));
    }
    assert_eq!(budget.used_bytes(), initial);
    Ok(())
}
