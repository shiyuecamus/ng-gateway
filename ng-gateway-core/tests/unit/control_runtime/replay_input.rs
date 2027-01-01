//! Pure ClientIntent serialization/receiving; no database, authentication or control execution.
use super::{tests::bounded_json, *};
use ng_gateway_domain::domain::control_request::ControlTargetExpectation;
use serde_json::{json, Value};
use std::{error::Error, io::Result as StdResult};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// One existing original domain supplies every actual output and work receipt in a case.
struct Receiving {
    original: ByteBudget,
    credit: Shared<DataLease>,
}
impl Receiving {
    fn new() -> StdResult<Self> {
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let credit = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        Ok(Self { original, credit })
    }
}

fn caller(revision: Option<u64>) -> ControlCaller {
    ControlCaller {
        broker: None,
        user: None,
        principal: "app:1".into(),
        scope: "control".into(),
        idempotency_key: "fixture".parse().expect("fixture key"),
        timeout_ms: Some(5000),
        expected_configuration_revision: revision.map(|v| v.try_into().expect("fixture revision")),
        expected_target: ControlTargetExpectation::default(),
        received_at: Instant::now(),
    }
}

/// The existing raw helper is the native behavior oracle, not an alternate receiver.
fn original(request: &ControlRequest, caller: &ControlCaller, maximum: u64) -> NGResult<Value> {
    bounded_json(
        &ClientIntent {
            request,
            expected_target: &caller.expected_target,
            timeout_ms: caller.timeout_ms,
            expected_configuration_revision: caller.expected_configuration_revision,
        },
        maximum,
    )
}

fn same_error(expected: NGError, actual: NGError) -> TestResult {
    match (expected, actual) {
        (NGError::ResourceExhausted(expected), NGError::ResourceExhausted(actual))
        | (NGError::ConfigurationError(expected), NGError::ConfigurationError(actual)) => {
            assert_eq!(actual, expected)
        }
        (NGError::Json(expected), NGError::Json(actual)) => {
            assert_eq!(actual.classify(), expected.classify());
            assert_eq!(actual.line(), expected.line());
            assert_eq!(actual.column(), expected.column());
            assert_eq!(actual.to_string(), expected.to_string());
        }
        (expected, actual) => {
            return Err(format!("native category changed: {expected:?} versus {actual:?}").into())
        }
    }
    Ok(())
}

/// Four public intent variants preserve their exact projection and optional decimal/null fields.
#[test]
fn received_client_intents_match_native_variants_decimal_null_and_f32() -> TestResult {
    let requests = [
        ControlRequest::PointWrite {
            point_id: 33.try_into()?,
            value: ControlValue::Typed(NGValue::Float32(0.1)),
        },
        ControlRequest::DevicePointWrite {
            device_id: None,
            device_name: "设备\"".into(),
            point_key: "a\\b".into(),
            value: ControlValue::Json(json!(u64::MAX)),
        },
        ControlRequest::Action {
            action_id: 7.try_into()?,
            params: json!({"array":[null,true,{},[]],"text":"\0中文","wide":u64::MAX}),
        },
        ControlRequest::DeviceAction {
            device_id: Some(2.try_into()?),
            device_name: None,
            command: "set".into(),
            params: None,
        },
    ];
    for request in &requests {
        for revision in [None, Some(i64::MAX as u64)] {
            let receiving = Receiving::new()?;
            let caller = caller(revision);
            let baseline = receiving.original.used_bytes();
            let expected = original(request, &caller, 65536)?;
            let value = ClientIntent::receive(request, &caller, 65536, &receiving.credit)?;
            let decoded: Value = serde_json::from_str(value.text())?;
            assert_eq!(decoded, expected);
            assert_eq!(
                decoded["expectedConfigurationRevision"],
                revision
                    .map(|number| json!(number.to_string()))
                    .unwrap_or(Value::Null)
            );
            assert_eq!(
                decoded["expectedTarget"],
                json!({"channelId":null,"deviceId":null})
            );
            if let ControlRequest::PointWrite {
                value: ControlValue::Typed(NGValue::Float32(input)),
                ..
            } = request
            {
                let received_number = &decoded["request"]["value"]["value"];
                assert_eq!(received_number, &json!(0.1_f64));
                assert_ne!(
                    received_number,
                    &json!(f64::from(*input)),
                    "the typed f32 payload must keep its original JSON representation"
                );
            }
            assert_eq!(receiving.credit.bytes(), 0);
            assert_eq!(
                receiving.original.used_bytes(),
                baseline + value.retained().bytes()
            );
            drop(value);
            assert_eq!(receiving.original.used_bytes(), baseline);
        }
    }
    Ok(())
}

/// Wide integers and binary octets keep their existing typed string encoding and byte cap.
#[test]
fn received_wide_and_binary_values_keep_native_encoding_without_full_binary_copy() -> TestResult {
    let values = [
        (NGValue::Int64(i64::MIN), i64::MIN.to_string()),
        (NGValue::UInt64(u64::MAX), u64::MAX.to_string()),
        (NGValue::Int128(i128::MIN), i128::MIN.to_string()),
        (NGValue::Binary(vec![0, 0xab, 0xff].into()), "00abff".into()),
    ];
    for (input, expected_text) in values {
        let receiving = Receiving::new()?;
        let request = ControlRequest::PointWrite {
            point_id: 33.try_into()?,
            value: ControlValue::Typed(input),
        };
        let caller = caller(None);
        let value = ClientIntent::receive(&request, &caller, 65536, &receiving.credit)?;
        let decoded: Value = serde_json::from_str(value.text())?;
        assert_eq!(decoded, original(&request, &caller, 65536)?);
        assert_eq!(decoded["request"]["value"]["encoding"], "typed");
        assert_eq!(decoded["request"]["value"]["value"], expected_text);
    }
    let receiving = Receiving::new()?;
    let request = ControlRequest::PointWrite {
        point_id: 33.try_into()?,
        value: ControlValue::Typed(NGValue::Binary(vec![0xab; 1024 * 1024].into())),
    };
    let caller = caller(None);
    let expected = original(&request, &caller, 65536)
        .err()
        .ok_or("oversized binary was accepted")?;
    let actual = ClientIntent::receive(&request, &caller, 65536, &receiving.credit)
        .err()
        .ok_or("received binary exceeded its byte cap")?;
    same_error(expected, actual)?;
    Ok(())
}

/// Size refusal still precedes a later NaN, and native parser depth errors remain NGError::Json.
#[test]
fn received_limit_first_nonfinite_and_parser_recursion_keep_original_errors() -> TestResult {
    for maximum in [1, 65536] {
        let receiving = Receiving::new()?;
        let caller = caller(None);
        let request = ControlRequest::PointWrite {
            point_id: 33.try_into()?,
            value: ControlValue::Typed(NGValue::Float64(f64::NAN)),
        };
        let expected = original(&request, &caller, maximum)
            .err()
            .ok_or("nonfinite oracle succeeded")?;
        let actual = ClientIntent::receive(&request, &caller, maximum, &receiving.credit)
            .err()
            .ok_or("received nonfinite succeeded")?;
        if maximum == 1 {
            assert!(matches!(&actual, NGError::ResourceExhausted(_)));
        } else {
            assert!(matches!(&actual, NGError::ConfigurationError(_)));
        }
        same_error(expected, actual)?;
        assert!(receiving.credit.bytes() > 0);
    }
    let mut params = Value::Null;
    for _ in 0..140 {
        params = Value::Array(vec![params]);
    }
    let request = ControlRequest::Action {
        action_id: 7.try_into()?,
        params,
    };
    let receiving = Receiving::new()?;
    let caller = caller(None);
    let expected = original(&request, &caller, 65536)
        .err()
        .ok_or("native parser depth was not enforced")?;
    let actual = ClientIntent::receive(&request, &caller, 65536, &receiving.credit)
        .err()
        .ok_or("received parser depth was not enforced")?;
    assert!(matches!(expected, NGError::Json(_)));
    assert!(matches!(&actual, NGError::ResourceExhausted(reason) if reason=="Control JSON depth"));
    assert!(receiving.credit.bytes() > 0);
    Ok(())
}

/// Only the final Value survives; byte buffers, revision strings and parser work retire locally.
#[test]
fn received_value_refuses_recovers_and_transfers_once_without_temporary_accumulation() -> TestResult
{
    let receiving = Receiving::new()?;
    let baseline = receiving.original.used_bytes();
    let request = ControlRequest::Action {
        action_id: 7.try_into()?,
        params: json!({"payload":"界".repeat(1024)}),
    };
    let caller = caller(Some(i64::MAX as u64));
    let pressure = receiving
        .original
        .reserve(receiving.original.limit() - baseline)
        .ok_or("pressure")?;
    assert!(matches!(
        ClientIntent::receive(&request, &caller, 65536, &receiving.credit),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(receiving.credit.bytes(), 0);
    drop(pressure);
    for _ in 0..4 {
        let value = ClientIntent::receive(&request, &caller, 65536, &receiving.credit)?;
        assert_eq!(receiving.credit.bytes(), 0);
        assert_eq!(
            receiving.original.used_bytes(),
            baseline + value.retained().bytes()
        );
        drop(value);
        assert_eq!(receiving.original.used_bytes(), baseline);
    }
    let value = ClientIntent::receive(&request, &caller, 65536, &receiving.credit)?;
    let retained = value.retained().bytes();
    let pressure = receiving
        .original
        .reserve(receiving.original.limit() - receiving.original.used_bytes())
        .ok_or("transfer pressure")?;
    let full = receiving.original.used_bytes();
    let value = value.transfer(&receiving.credit)?;
    assert_eq!(receiving.original.used_bytes(), full);
    assert_eq!(receiving.credit.bytes(), retained);
    drop(pressure);
    let original = receiving.original.clone();
    let value = BackingOwner::new(value, receiving.credit.clone());
    let last = receiving.credit.clone();
    drop(receiving);
    assert_eq!(
        serde_json::from_str::<Value>(value.text())?["request"]["params"]["payload"]
            .as_str()
            .map(str::len),
        Some(3 * 1024)
    );
    drop(value);
    assert!(original.used_bytes() > ByteBudget::control_bytes()?);
    drop(last);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

/// The real writer distinguishes its original business limit from new backing admission.
#[test]
fn received_writer_growth_refusal_and_exact_business_boundary_remain_distinct() -> TestResult {
    let request = ControlRequest::PointWrite {
        point_id: 33.try_into()?,
        value: ControlValue::Json(json!(true)),
    };
    let caller = caller(None);
    let intent = ClientIntent {
        request: &request,
        expected_target: &caller.expected_target,
        timeout_ms: caller.timeout_ms,
        expected_configuration_revision: None,
    };
    let expected_bytes = serde_json::to_vec(&intent)?;
    for maximum in [expected_bytes.len(), expected_bytes.len() - 1] {
        let receiving = Receiving::new()?;
        let actual = ClientIntent::receive(
            &request,
            &caller,
            u64::try_from(maximum)?,
            &receiving.credit,
        );
        if maximum == expected_bytes.len() {
            assert_eq!(
                serde_json::from_str::<Value>(actual?.text())?,
                original(&request, &caller, u64::try_from(maximum)?)?
            );
        } else {
            assert!(matches!(actual, Err(NGError::ResourceExhausted(_))));
        }
    }
    let receiving = Receiving::new()?;
    let mut output = ByteLease::new(receiving.original.clone());
    let writer = ControlJsonBytes::new(&receiving.original, 65536)?;
    let pressure = receiving
        .original
        .reserve(receiving.original.limit() - receiving.original.used_bytes())
        .ok_or("growth pressure")?;
    assert!(matches!(
        writer.encode(&intent, &receiving.credit, &mut output),
        Err(NGError::DataAdmission)
    ));
    assert_eq!(receiving.credit.bytes(), 0);
    drop(pressure);
    let writer = ControlJsonBytes::new(&receiving.original, 0)?;
    let message_bytes = "Control JSON bytes".len();
    let pressure = receiving
        .original
        .reserve(receiving.original.limit() - receiving.original.used_bytes() - message_bytes)
        .ok_or("business refusal pressure")?;
    let error = writer
        .encode(&intent, &receiving.credit, &mut output)
        .err()
        .ok_or("zero byte cap succeeded")?;
    assert!(
        matches!(&error, NGError::ResourceExhausted(message) if message == "Control JSON bytes")
    );
    drop(error);
    drop(pressure);
    Ok(())
}
