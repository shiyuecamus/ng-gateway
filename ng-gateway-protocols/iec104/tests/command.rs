use ng_proto_iec104::{
    asdu::{Address, Cause, Identifier, Transmission, TypeId, VariableStructure, IDENTIFIER_BYTES},
    command::{
        CounterQualifier, Double, Error, Freeze, InitializationCause, InterrogationQualifier,
        Message, Object, OutputMode, Regulating, Request, SetpointQualifier, Single, StepDirection,
        SwitchState, Value, MAX_BYTES,
    },
    information::NormalizedValue,
    time::{Elapsed, Full},
};
use std::error::Error as StdError;

fn identifier(type_id: TypeId, cause: Cause) -> Result<Identifier, Box<dyn StdError>> {
    Ok(Identifier {
        type_id,
        variable: VariableStructure::try_from((false, 1))?,
        transmission: Transmission {
            test: true,
            negative: false,
            cause,
        },
        originator: 9,
        common_address: 0x1234,
    })
}

/// Encode only a qualified request and check that denial leaves the destination intact.
fn check_request(
    message: Message,
    wire: &[u8],
    denied: Option<Error>,
) -> Result<(), Box<dyn StdError>> {
    let mut original = [0; MAX_BYTES];
    let received = message.write(&mut original)?;
    assert_eq!(&original[IDENTIFIER_BYTES..received], wire);
    let mut output = [0xa5; MAX_BYTES];
    let result =
        Request::try_from(message).and_then(|request| Message::from(request).write(&mut output));
    if let Some(expected) = denied {
        assert_eq!(result, Err(expected));
        assert_eq!(output, [0xa5; MAX_BYTES]);
    } else {
        let written = result?;
        assert_eq!(received, written);
        assert_eq!(output[..written], original[..written]);
    }
    Ok(())
}

/// All command octets stay observable. Reserved states and private qualifiers stay inadmissible.
#[test]
fn every_control_octet_keeps_its_received_layout_and_request_admission(
) -> Result<(), Box<dyn StdError>> {
    let (sco, dco, rco, qos) = (
        identifier(TypeId::C_SC_NA_1, Cause::Activation)?,
        identifier(TypeId::C_DC_NA_1, Cause::Activation)?,
        identifier(TypeId::C_RC_NA_1, Cause::Activation)?,
        identifier(TypeId::C_SE_NA_1, Cause::Activation)?,
    );
    for raw in 0..=u8::MAX {
        let state = raw % 4;
        let mode = raw / 4 % 32;
        let selected = raw >= 128;
        let invalid_mode = || {
            (mode > 3).then_some(Error::Field {
                field: "QU",
                value: mode,
            })
        };
        let output_mode = if mode <= 3 {
            Ok(mode)
        } else {
            Err(Error::Field {
                field: "QU",
                value: mode,
            })
        };
        let body = [7, 0, 1, raw];
        let single = Message::try_from((sco, body.as_slice()))?;
        let double = Message::try_from((dco, body.as_slice()))?;
        let regulating = Message::try_from((rco, body.as_slice()))?;
        let Value::Single(single_value) = single.object().value else {
            return Err("SCO absent".into());
        };
        let Value::Double(double_value) = double.object().value else {
            return Err("DCO absent".into());
        };
        let Value::Regulating(regulating_value) = regulating.object().value else {
            return Err("RCO absent".into());
        };
        assert_eq!(u8::from(single_value), raw);
        assert_eq!(u8::from(double_value), raw);
        assert_eq!(u8::from(regulating_value), raw);
        assert_eq!(single_value.state(), raw % 2 == 1);
        assert_eq!(single_value.select(), selected);
        assert_eq!(double_value.select(), selected);
        assert_eq!(regulating_value.select(), selected);
        assert_eq!(single_value.output_mode().map(u8::from), output_mode);
        assert_eq!(double_value.output_mode().map(u8::from), output_mode);
        assert_eq!(regulating_value.output_mode().map(u8::from), output_mode);
        let double_state = match state {
            1 => Ok(SwitchState::Off),
            2 => Ok(SwitchState::On),
            _ => Err(Error::Field {
                field: "DCS",
                value: state,
            }),
        };
        let direction = match state {
            1 => Ok(StepDirection::Lower),
            2 => Ok(StepDirection::Higher),
            _ => Err(Error::Field {
                field: "RCS",
                value: state,
            }),
        };
        assert_eq!(double_value.state(), double_state);
        assert_eq!(regulating_value.direction(), direction);
        check_request(
            single,
            &body,
            if state >= 2 {
                Some(Error::Field {
                    field: "SCO reserved bit",
                    value: raw,
                })
            } else {
                invalid_mode()
            },
        )?;
        check_request(double, &body, double_state.err().or_else(invalid_mode))?;
        check_request(regulating, &body, direction.err().or_else(invalid_mode))?;

        let body = [7, 0, 1, 0, 0x80, raw];
        let normalized = Message::try_from((qos, body.as_slice()))?;
        let Value::Normalized { value, qualifier } = normalized.object().value else {
            return Err("QOS absent".into());
        };
        assert_eq!(i16::from(value), i16::MIN);
        assert_eq!(u8::from(qualifier), raw);
        assert_eq!(qualifier.level(), raw % 128);
        assert_eq!(qualifier.select(), selected);
        assert_eq!(SetpointQualifier::new(selected, raw % 128)?, qualifier);
        check_request(
            normalized,
            &body,
            (raw % 128 != 0).then_some(Error::Field {
                field: "QL",
                value: raw % 128,
            }),
        )?;
    }
    assert_eq!(
        SetpointQualifier::new(false, 128),
        Err(Error::Field {
            field: "QL",
            value: 128
        })
    );
    Ok(())
}

/// Literal constructor vectors are independently exercised by the pinned public C implementation.
struct Case {
    type_id: TypeId,
    element: Vec<u8>,
    value: Value,
    time: Option<Full>,
}

fn cases() -> Result<Vec<Case>, Box<dyn StdError>> {
    let time = Full::from([0xd2, 4, 18, 3, 5, 6, 26]);
    let qos = SetpointQualifier::new(true, 0)?;
    let mut cases = Vec::new();
    for (types, value, bytes) in [
        (
            [45, 58],
            Value::Single(Single::new(true, true, OutputMode::ShortPulse)),
            vec![0x85],
        ),
        (
            [46, 59],
            Value::Double(Double::new(SwitchState::On, true, OutputMode::Persistent)),
            vec![0x8e],
        ),
        (
            [47, 60],
            Value::Regulating(Regulating::new(
                StepDirection::Lower,
                true,
                OutputMode::LongPulse,
            )),
            vec![0x89],
        ),
        (
            [48, 61],
            Value::Normalized {
                value: NormalizedValue::from(-16384),
                qualifier: qos,
            },
            vec![0, 0xc0, 0x80],
        ),
        (
            [49, 62],
            Value::Scaled {
                value: -12345,
                qualifier: qos,
            },
            vec![0xc7, 0xcf, 0x80],
        ),
        (
            [50, 63],
            Value::ShortFloat {
                bits: (-2.5f32).to_bits(),
                qualifier: qos,
            },
            vec![0, 0, 0x20, 0xc0, 0x80],
        ),
        (
            [51, 64],
            Value::Bitstring(0x89abcdef),
            vec![0xef, 0xcd, 0xab, 0x89],
        ),
    ] {
        for (type_id, time) in types.into_iter().zip([None, Some(time)]) {
            let mut element = bytes.clone();
            if let Some(time) = time {
                element.extend(<[u8; 7]>::from(time));
            }
            cases.push(Case {
                type_id: TypeId::try_from(type_id)?,
                element,
                value,
                time,
            });
        }
    }
    for (type_id, value, element) in [
        (
            70,
            Value::Initialization(InitializationCause::from(0x82)),
            vec![0x82],
        ),
        (100, Value::Interrogation(36), vec![36]),
        (101, Value::CounterInterrogation(0xc5), vec![0xc5]),
        (102, Value::Read, vec![]),
        (
            103,
            Value::ClockSynchronization(time),
            <[u8; 7]>::from(time).to_vec(),
        ),
        (104, Value::Test(0x55aa), vec![0xaa, 0x55]),
        (105, Value::Reset(2), vec![2]),
        (106, Value::Delay(Elapsed::from(1234)), vec![0xd2, 4]),
        (
            107,
            Value::TimedTest {
                sequence: 0x1234,
                time,
            },
            {
                let mut bytes = vec![0x34, 0x12];
                bytes.extend(<[u8; 7]>::from(time));
                bytes
            },
        ),
    ] {
        cases.push(Case {
            type_id: TypeId::try_from(type_id)?,
            value,
            element,
            time: None,
        });
    }
    Ok(cases)
}

/// All23 formats retain literal values, source times, full IOA and independent COT/OA/CA facts.
#[test]
fn every_process_and_system_format_preserves_complete_original_fields(
) -> Result<(), Box<dyn StdError>> {
    let cases = cases()?;
    assert_eq!(cases.len(), 23);
    for case in cases {
        for address in [7, 0x010007, 0xffffff] {
            let id = identifier(case.type_id, Cause::ActivationCon)?;
            let object = Object {
                address: Address::try_from(address)?,
                value: case.value,
                time: case.time,
            };
            let mut payload = <[u8; 3]>::from(object.address).to_vec();
            payload.extend(&case.element);
            let decoded = Message::try_from((id, payload.as_slice()))?;
            assert_eq!(decoded.identifier(), id);
            assert_eq!(decoded.object(), object, "{:?}", case.type_id);
            let mut output = [0xab; MAX_BYTES + 1];
            let used = decoded.write(&mut output)?;
            assert_eq!(
                &output[..IDENTIFIER_BYTES],
                &<[u8; IDENTIFIER_BYTES]>::from(id)
            );
            assert_eq!(&output[IDENTIFIER_BYTES..used], payload.as_slice());
            assert!(output[used..].iter().all(|byte| *byte == 0xab));
            assert!(Message::try_from((id, &payload[..payload.len() - 1])).is_err());
            payload.push(0);
            assert!(Message::try_from((id, payload.as_slice())).is_err());
            let mut count = id;
            count.variable = VariableStructure::try_from((false, 2))?;
            assert!(Message::try_from((count, object)).is_err());
            count.variable = VariableStructure::try_from((true, 1))?;
            assert!(Message::try_from((count, object)).is_err());
            let mut small = [0xcc; 8];
            assert!(matches!(
                decoded.write(&mut small),
                Err(Error::Buffer { .. })
            ));
            assert_eq!(small, [0xcc; 8]);
        }
    }
    Ok(())
}

/// Received diagnostics are inspectable without authorizing a request or manufacturing default fields.
#[test]
fn invalid_states_qualifiers_time_and_causes_do_not_become_outgoing_requests(
) -> Result<(), Box<dyn StdError>> {
    let id = identifier(TypeId::C_DC_NA_1, Cause::Activation)?;
    for raw in [0, 3, 4, 0x83, 0x82 | (4 << 2)] {
        let message = Message::try_from((id, &[7, 0, 1, raw][..]))?;
        assert_eq!(message.object().value, Value::Double(Double::from(raw)));
        assert!(Request::try_from(message).is_err());
    }
    for value in [0, 3, 4, 255] {
        assert!(SwitchState::try_from(value).is_err());
        assert!(StepDirection::try_from(value).is_err());
    }
    for raw in [2, 3, 0x11] {
        let message = Message::try_from((
            identifier(TypeId::C_SC_NA_1, Cause::Activation)?,
            &[7, 0, 0, raw][..],
        ))?;
        assert!(Request::try_from(message).is_err());
    }
    let object = Object {
        address: Address::from([7, 0, 1]),
        value: Value::Single(Single::new(true, false, OutputMode::DeviceDefault)),
        time: None,
    };
    for cause in [
        Cause::ActivationCon,
        Cause::ActivationTerm,
        Cause::Spontaneous,
        Cause::UnknownIOA,
    ] {
        let message = Message::try_from((identifier(TypeId::C_SC_NA_1, cause)?, object))?;
        assert_eq!(message.identifier().transmission.cause, cause);
        assert!(matches!(Request::try_from(message), Err(Error::Cause(_))));
    }
    let mut negative = id;
    negative.transmission.negative = true;
    assert!(Request::try_from(Message::try_from((
        negative,
        Object {
            value: Value::Double(Double::new(
                SwitchState::On,
                false,
                OutputMode::DeviceDefault
            )),
            ..object
        }
    ))?)
    .is_err());
    assert!(
        Message::try_from((identifier(TypeId::C_SC_TA_1, Cause::Activation)?, object)).is_err()
    );
    let invalid_time = Full::from([0xff, 0xff, 0xff, 0xff, 0, 0, 0]);
    let timed = Message::try_from((
        identifier(TypeId::C_SC_TA_1, Cause::Activation)?,
        Object {
            time: Some(invalid_time),
            ..object
        },
    ))?;
    assert_eq!(timed.object().time, Some(invalid_time));
    assert!(matches!(Request::try_from(timed), Err(Error::Time)));
    let extra = Object {
        time: Some(Full::from([0, 0, 0, 0, 1, 1, 26])),
        ..object
    };
    assert!(Message::try_from((identifier(TypeId::C_SC_NA_1, Cause::Activation)?, extra)).is_err());
    let float = Object {
        value: Value::ShortFloat {
            bits: f32::NAN.to_bits(),
            qualifier: SetpointQualifier::new(false, 0)?,
        },
        ..object
    };
    assert!(matches!(
        Request::try_from(Message::try_from((
            identifier(TypeId::C_SE_NC_1, Cause::Activation)?,
            float
        ))?),
        Err(Error::Float)
    ));
    assert!(SetpointQualifier::new(false, 128).is_err());
    Ok(())
}

/// System requests preserve explicit cause/address/FRZ and never rewrite responses into activations.
#[test]
fn system_request_policy_keeps_qualifiers_cause_and_irrelevant_addresses_exact(
) -> Result<(), Box<dyn StdError>> {
    for case in cases()?
        .into_iter()
        .filter(|case| u8::from(case.type_id) >= 70)
    {
        let cause = if case.type_id == TypeId::C_RD_NA_1 {
            Cause::Request
        } else {
            Cause::Activation
        };
        let id = identifier(case.type_id, cause)?;
        let object = Object {
            address: Address::default(),
            value: case.value,
            time: case.time,
        };
        let message = Message::try_from((id, object))?;
        if case.type_id == TypeId::M_EI_NA_1 {
            assert!(Request::try_from(message).is_err());
            continue;
        }
        let request = Request::try_from(message)?;
        assert_eq!(Message::from(request).identifier(), id);
        let mut wrong = id;
        wrong.transmission.cause = Cause::ActivationCon;
        assert!(Request::try_from(Message::try_from((wrong, object))?).is_err());
        if case.type_id != TypeId::C_RD_NA_1 {
            let wrong_address = Object {
                address: Address::from([7, 0, 1]),
                ..object
            };
            assert!(matches!(
                Request::try_from(Message::try_from((id, wrong_address))?),
                Err(Error::SystemAddress)
            ));
        }
    }
    for qoi in 0..=255 {
        assert_eq!(
            InterrogationQualifier::try_from(qoi).is_ok(),
            (20..=36).contains(&qoi)
        );
    }
    for raw in 0..=255 {
        let expected = (1..=5).contains(&(raw & 0x3f));
        assert_eq!(CounterQualifier::try_from(raw).is_ok(), expected);
        if let Ok(value) = CounterQualifier::try_from(raw) {
            assert_eq!(value.group(), raw & 0x3f);
            assert_eq!(
                value.freeze(),
                [
                    Freeze::Read,
                    Freeze::WithoutReset,
                    Freeze::WithReset,
                    Freeze::CounterReset
                ][usize::from(raw / 64)]
            );
            assert_eq!(u8::from(value), raw);
        }
        let initialization = InitializationCause::from(raw);
        assert_eq!(u8::from(initialization), raw);
        assert_eq!(initialization.cause(), raw & 0x7f);
        assert_eq!(initialization.parameters_changed(), raw & 0x80 != 0);
    }
    Ok(())
}

/// Original timed-test regression retains exact TypeID107, sequence and caller-owned timestamp.
#[test]
fn timed_test_command_preserves_exact_identity_sequence_and_source_time(
) -> Result<(), Box<dyn StdError>> {
    let time = Full::from([0xd2, 4, 18, 3, 5, 6, 26]);
    let id = identifier(TypeId::C_TS_TA_1, Cause::Activation)?;
    let message = Message::try_from((
        id,
        Object {
            address: Address::default(),
            value: Value::TimedTest {
                sequence: 0x1234,
                time,
            },
            time: None,
        },
    ))?;
    let admitted = Message::from(Request::try_from(message)?);
    let mut output = [0; MAX_BYTES];
    let used = admitted.write(&mut output)?;
    assert_eq!(
        &output[IDENTIFIER_BYTES..used],
        &[0, 0, 0, 0x34, 0x12, 0xd2, 4, 18, 3, 5, 6, 26]
    );
    Ok(())
}

/// NVA uses actual normalized units and a bounded documented quantization step, never integer casting.
#[test]
fn normalized_values_round_trip_all_native_codes_and_deny_clamping() -> Result<(), Box<dyn StdError>>
{
    for code in i16::MIN..=i16::MAX {
        let normalized = NormalizedValue::from(code);
        let value = f64::from(normalized);
        assert_eq!(NormalizedValue::try_from(value)?, normalized);
    }
    for (value, code) in [
        (-1.0, i16::MIN),
        (-0.5, -16384),
        (0.0, 0),
        (0.5, 16384),
        (0.1, 3277),
    ] {
        assert_eq!(i16::from(NormalizedValue::try_from(value)?), code);
    }
    for value in [-1.01, 1.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        assert!(NormalizedValue::try_from(value).is_err());
    }
    Ok(())
}
