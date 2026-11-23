//! Independent IEC control report frames and fail-closed correlation shapes.
//! The fixed peer uses one generated model in all three edition modes.

use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as BudgetLimits},
    ber::EncodeLimits,
    mms::{
        codec::{
            self, InformationReport, ObjectName, Pdu, Response, TypeComponent, TypeSpecification,
            VariableAccess,
        },
        control::{
            self,
            layout::{
                CheckedPhase, Checks, ControlFields, ControlObject, Layout, Model, TimestampKind,
            },
            operation::Operation,
            ControlReport, ControlTimestamp, Origin,
        },
        data::{AccessResult, BinaryTime, Data},
    },
};
use std::{borrow::Cow, error::Error, path::PathBuf};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VectorPhase {
    Select,
    SelectWithValue,
    Operate,
    Cancel,
}

fn vector(name: &str) -> TestResult<Vec<u8>> {
    let line = include_str!("fixtures/control_peer_vectors.txt")
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .ok_or("missing independent control report vector")?;
    decode_hex(line)
}

fn decode_hex(line: &str) -> TestResult<Vec<u8>> {
    if !line.len().is_multiple_of(2) {
        return Err("control vector has odd hexadecimal length".into());
    }
    line.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| -> TestResult<u8> { Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?) })
        .collect::<TestResult<Vec<_>>>()
}

#[test]
#[ignore = "requires live fixed-commit libIEC61850 control capture"]
fn live_independent_peer_control_terminations_keep_their_exact_wire_identity() -> TestResult {
    let edition = std::env::var("NG_IEC61850_PEER_EDITION")?;
    if !matches!(edition.as_str(), "ed1" | "ed2" | "ed21") {
        return Err("unsupported live control peer edition".into());
    }
    let path = PathBuf::from(std::env::var("NG_IEC61850_CONTROL_CAPTURE_PATH")?);
    if !path.is_absolute() || !path.is_file() {
        return Err("live control capture must be an existing absolute file".into());
    }
    let capture = std::fs::read_to_string(path)?;
    let mut verified_types = 0usize;
    for line in capture
        .lines()
        .filter_map(|line| line.strip_prefix("received="))
    {
        let raw = decode_hex(line)?;
        let mut budget = DecodeBudget::new(BudgetLimits::default())?;
        if let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
        {
            let model = [
                Model::DirectNormal,
                Model::SelectNormal,
                Model::DirectEnhanced,
                Model::SelectEnhanced,
            ]
            .get(verified_types)
            .copied()
            .ok_or("live peer returned an extra control type")?;
            let item = format!("GGIO1$CO$SPCSO{}", verified_types + 1);
            let object = ControlObject::new("simpleIOGenericIO", &item)?;
            let (layout, value_type) = Layout::from_type(object, model, &specification)?;
            assert!(matches!(value_type, TypeSpecification::Boolean));
            assert_eq!(layout.model(), model);
            verified_types += 1;
        }
    }
    if verified_types != 4 {
        return Err("live peer did not return four control type specifications".into());
    }
    let reports = capture
        .lines()
        .filter_map(|line| line.strip_prefix("received=a3"))
        .map(|tail| decode_hex(&format!("a3{tail}")))
        .collect::<TestResult<Vec<_>>>()?;
    if reports.len() != 4 {
        return Err("live peer did not emit one rejection and three terminations".into());
    }
    for (index, raw) in reports.iter().enumerate() {
        match (index, classify(raw)?) {
            (1, Some(ControlReport::ApplicationError(diagnosis))) => {
                assert_eq!(
                    diagnosis.object_reference,
                    "simpleIOGenericIO/GGIO1$CO$SPCSO3$Oper"
                );
                assert_eq!(diagnosis.error, 3);
                assert_eq!(diagnosis.additional_cause, 10);
            }
            (
                0 | 2 | 3,
                Some(ControlReport::CommandTermination {
                    object,
                    operate,
                    error,
                }),
            ) => {
                assert_eq!(object.domain, "simpleIOGenericIO");
                assert_eq!(
                    object.item,
                    if index == 0 {
                        "GGIO1$CO$SPCSO3$Oper"
                    } else {
                        "GGIO1$CO$SPCSO4$Oper"
                    }
                );
                assert_eq!(operate.origin.identifier.as_ref(), b"ng-gateway-lab");
                assert!(operate.control_number.is_some());
                if index == 3 {
                    let diagnosis = error.ok_or("negative termination lacks LastApplError")?;
                    assert_eq!(diagnosis.error, 3);
                    assert_eq!(diagnosis.additional_cause, 10);
                } else if error.is_some() {
                    return Err("positive termination carried a negative diagnosis".into());
                }
            }
            _ => return Err("live peer emitted another unconfirmed service".into()),
        }
    }
    Ok(())
}

fn classify(raw: &[u8]) -> TestResult<Option<ControlReport<'_>>> {
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Unconfirmed(information) = codec::decode(raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent vector is not InformationReport".into());
    };
    Ok(control::classify(information)?)
}

#[test]
fn independent_control_object_types_are_validated_for_each_control_model() -> TestResult {
    for (index, model) in [
        Model::DirectNormal,
        Model::SelectNormal,
        Model::DirectEnhanced,
        Model::SelectEnhanced,
    ]
    .into_iter()
    .enumerate()
    {
        let raw = vector(&format!("type_spcso{}", index + 1))?;
        let mut budget = DecodeBudget::new(BudgetLimits::default())?;
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
        else {
            return Err("independent control type response is not GVA".into());
        };
        let item = format!("GGIO1$CO$SPCSO{}", index + 1);
        let object = ControlObject::new("simpleIOGenericIO", &item)?;
        let (layout, value_type) = Layout::from_type(object, model, &specification)?;
        assert_eq!(layout.model(), model);
        assert!(matches!(value_type, TypeSpecification::Boolean));
        assert_eq!(layout.operate().operate_time(), None);
        assert!(layout.operate().has_control_number());
        assert_eq!(layout.operate().timestamp(), TimestampKind::Utc);
        assert_eq!(layout.select_with_value().is_some(), index == 3);
        assert_eq!(layout.cancel_layout().is_some(), index > 0);
    }
    Ok(())
}

#[test]
fn control_type_conflicts_and_unverified_request_fields_are_rejected() -> TestResult {
    assert!(Model::try_from(0).is_err());
    assert!(ControlObject::new("", "GGIO1$CO$SPCSO2").is_err());
    assert!(ControlObject::new("simpleIOGenericIO", "GGIO1$ST$SPCSO2").is_err());
    assert!(ControlObject::new("simpleIOGenericIO", "GGIO1$CO$SPCSO2$Oper").is_err());

    let raw = vector("type_spcso2")?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes {
            mut specification, ..
        },
        ..
    } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent SBO control type is not GVA".into());
    };
    let object = ControlObject::new("simpleIOGenericIO", "GGIO1$CO$SPCSO2")?;
    assert!(Layout::from_type(object.clone(), Model::DirectNormal, &specification).is_err());
    let TypeSpecification::Structure { components, .. } = &mut specification else {
        return Err("SBO control object is not a structure".into());
    };
    components.retain(|component| component.name.as_deref() != Some("Cancel"));
    assert!(Layout::from_type(object, Model::SelectNormal, &specification).is_err());

    let raw = vector("type_spcso4")?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent enhanced control type is not GVA".into());
    };
    let object = ControlObject::new("simpleIOGenericIO", "GGIO1$CO$SPCSO4")?;
    let (layout, value_type) = Layout::from_type(object, Model::SelectEnhanced, &specification)?;
    assert!(matches!(value_type, TypeSpecification::Boolean));
    let fields = |control_number, timestamp, category| ControlFields {
        value: Data::Boolean(true),
        origin: Origin {
            category,
            identifier: Cow::Borrowed(b"ng-gateway-lab"),
        },
        control_number,
        timestamp,
        test: false,
    };
    let checks = Checks {
        synchronism: false,
        interlocking: false,
    };
    assert!(layout.select().is_err());
    assert!(layout
        .checked_write(
            CheckedPhase::Operate,
            fields(None, ControlTimestamp::Utc([0; 8]), 3),
            checks,
        )
        .is_err());
    assert!(layout
        .checked_write(
            CheckedPhase::Operate,
            fields(Some(1), ControlTimestamp::Binary([0; 6]), 3),
            checks,
        )
        .is_err());
    assert!(layout
        .checked_write(
            CheckedPhase::Operate,
            fields(Some(1), ControlTimestamp::Utc([0; 8]), 9),
            checks,
        )
        .is_err());

    let raw = vector("type_spcso1")?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent direct control type is not GVA".into());
    };
    let object = ControlObject::new("simpleIOGenericIO", "GGIO1$CO$SPCSO1")?;
    let (layout, _) = Layout::from_type(object, Model::DirectNormal, &specification)?;
    assert!(layout
        .cancel(fields(Some(1), ControlTimestamp::Utc([0; 8]), 3))
        .is_err());
    Ok(())
}

#[test]
fn control_origin_identifier_obeys_the_actual_online_octet_length() -> TestResult {
    let raw = vector("type_spcso1")?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes {
            mut specification, ..
        },
        ..
    } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent direct control type is not GVA".into());
    };
    let TypeSpecification::Structure { components, .. } = &mut specification else {
        return Err("control object is not a structure".into());
    };
    let operate = components
        .iter_mut()
        .find(|component| component.name.as_deref() == Some("Oper"))
        .ok_or("control object lacks Oper")?;
    let TypeSpecification::Structure {
        components: fields, ..
    } = &mut operate.specification
    else {
        return Err("Oper is not a structure".into());
    };
    let origin = fields
        .iter_mut()
        .find(|field| field.name.as_deref() == Some("origin"))
        .ok_or("Oper lacks origin")?;
    let TypeSpecification::Structure {
        components: origin_fields,
        ..
    } = &mut origin.specification
    else {
        return Err("origin is not a structure".into());
    };
    let identifier = origin_fields
        .iter_mut()
        .find(|field| field.name.as_deref() == Some("orIdent"))
        .ok_or("origin lacks orIdent")?;
    identifier.specification = TypeSpecification::OctetString(5);
    let object = ControlObject::new("simpleIOGenericIO", "GGIO1$CO$SPCSO1")?;
    let (layout, _) = Layout::from_type(object, Model::DirectNormal, &specification)?;
    assert_eq!(layout.operate().origin_identifier_size(), 5);
    assert!(layout.operate().accepts_origin_identifier(5));
    assert!(!layout.operate().accepts_origin_identifier(14));
    let checks = Checks {
        synchronism: false,
        interlocking: false,
    };
    let fields = |identifier: &'static [u8]| ControlFields {
        value: Data::Boolean(true),
        origin: Origin {
            category: 3,
            identifier: Cow::Borrowed(identifier),
        },
        control_number: Some(1),
        timestamp: ControlTimestamp::Utc([0; 8]),
        test: false,
    };
    assert!(layout
        .checked_write(CheckedPhase::Operate, fields(b"ng-gateway-lab"), checks)
        .is_err());
    assert!(layout
        .checked_write(CheckedPhase::Operate, fields(b"lab42"), checks)
        .is_ok());
    assert!(Operation::new(
        &layout,
        &Origin {
            category: 3,
            identifier: Cow::Borrowed(b"ng-gateway-lab"),
        },
        Some(1),
        ControlTimestamp::Utc([0; 8]),
        false,
        checks,
    )
    .is_err());
    Ok(())
}

#[test]
fn online_control_type_variants_are_checked_without_a_global_edition_guess() -> TestResult {
    let raw = vector("type_spcso4")?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes {
            mut specification, ..
        },
        ..
    } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent control type response is not GVA".into());
    };
    let TypeSpecification::Structure { components, .. } = &mut specification else {
        return Err("control object is not a structure".into());
    };
    for service in components.iter_mut() {
        let TypeSpecification::Structure {
            components: fields, ..
        } = &mut service.specification
        else {
            return Err("control service is not a structure".into());
        };
        fields.insert(
            1,
            TypeComponent {
                name: Some(Cow::Borrowed("operTm")),
                specification: TypeSpecification::UtcTime,
            },
        );
        fields
            .iter_mut()
            .find(|field| field.name.as_deref() == Some("T"))
            .ok_or("control service lacks T")?
            .specification = TypeSpecification::BinaryTime(true);
        fields.retain(|field| field.name.as_deref() != Some("ctlNum"));
    }
    let object = ControlObject::new("simpleIOGenericIO", "GGIO1$CO$SPCSO4")?;
    let (layout, value_type) =
        Layout::from_type(object.clone(), Model::SelectEnhanced, &specification)?;
    assert!(matches!(value_type, TypeSpecification::Boolean));
    assert_eq!(layout.operate().operate_time(), Some(TimestampKind::Utc));
    assert!(!layout.operate().has_control_number());
    assert_eq!(layout.operate().timestamp(), TimestampKind::Binary);
    assert_eq!(layout.select_with_value(), Some(layout.operate()));
    assert_eq!(layout.cancel_layout(), Some(layout.operate()));

    let fields = || ControlFields {
        value: Data::Boolean(true),
        origin: Origin {
            category: 3,
            identifier: Cow::Borrowed(b"ng-gateway-lab"),
        },
        control_number: None,
        timestamp: ControlTimestamp::Binary([1, 2, 3, 4, 5, 6]),
        test: false,
    };
    for phase in [CheckedPhase::SelectWithValue, CheckedPhase::Operate] {
        let codec::Request::Write { values, .. } = layout.checked_write(
            phase,
            fields(),
            Checks {
                synchronism: true,
                interlocking: false,
            },
        )?
        else {
            return Err("checked control phase was not MMS Write".into());
        };
        let [Data::Structure(fields)] = <[Data<'_>; 1]>::try_from(values)
            .map_err(|_| "checked control Write has an invalid value list")?
        else {
            return Err("checked control Write has no structure".into());
        };
        assert_eq!(fields.len(), 6);
        assert!(matches!(fields.get(1), Some(Data::UtcTime(time)) if *time == [0; 8]));
        assert!(matches!(
            fields.get(3),
            Some(Data::BinaryTime(BinaryTime::TimeAndDate([
                1, 2, 3, 4, 5, 6
            ])))
        ));
        let Some(Data::BitString(check)) = fields.get(5) else {
            return Err("checked control has no Check value".into());
        };
        let check = check.as_bits()?;
        assert_eq!(check.bit(0), Some(true));
        assert_eq!(check.bit(1), Some(false));
    }
    let codec::Request::Write { values, .. } = layout.cancel(fields())? else {
        return Err("Cancel was not MMS Write".into());
    };
    let [Data::Structure(fields)] =
        <[Data<'_>; 1]>::try_from(values).map_err(|_| "Cancel Write has an invalid value list")?
    else {
        return Err("Cancel Write has no structure".into());
    };
    assert_eq!(fields.len(), 5);
    assert!(matches!(fields.get(1), Some(Data::UtcTime(time)) if *time == [0; 8]));
    assert!(matches!(
        fields.get(3),
        Some(Data::BinaryTime(BinaryTime::TimeAndDate([
            1, 2, 3, 4, 5, 6
        ])))
    ));

    let TypeSpecification::Structure { components, .. } = &mut specification else {
        return Err("control object is not a structure".into());
    };
    let cancel = components
        .iter_mut()
        .find(|component| component.name.as_deref() == Some("Cancel"))
        .ok_or("control object lacks Cancel")?;
    let TypeSpecification::Structure {
        components: fields, ..
    } = &mut cancel.specification
    else {
        return Err("Cancel is not a structure".into());
    };
    fields
        .iter_mut()
        .find(|field| field.name.as_deref() == Some("T"))
        .ok_or("Cancel lacks T")?
        .specification = TypeSpecification::UtcTime;
    assert!(Layout::from_type(object, Model::SelectEnhanced, &specification).is_err());
    Ok(())
}

#[test]
fn control_requests_match_independent_client_wire_values() -> TestResult {
    for (name, index, model, phase) in [
        (
            "request_direct_normal",
            1,
            Model::DirectNormal,
            VectorPhase::Operate,
        ),
        (
            "request_sbo_normal_select",
            2,
            Model::SelectNormal,
            VectorPhase::Select,
        ),
        (
            "request_sbo_normal_operate",
            2,
            Model::SelectNormal,
            VectorPhase::Operate,
        ),
        (
            "request_sbo_normal_cancel",
            2,
            Model::SelectNormal,
            VectorPhase::Cancel,
        ),
        (
            "request_direct_enhanced",
            3,
            Model::DirectEnhanced,
            VectorPhase::Operate,
        ),
        (
            "request_sbo_enhanced_select",
            4,
            Model::SelectEnhanced,
            VectorPhase::SelectWithValue,
        ),
        (
            "request_sbo_enhanced_operate",
            4,
            Model::SelectEnhanced,
            VectorPhase::Operate,
        ),
        (
            "request_sbo_enhanced_cancel",
            4,
            Model::SelectEnhanced,
            VectorPhase::Cancel,
        ),
    ] {
        let type_raw = vector(&format!("type_spcso{index}"))?;
        let mut budget = DecodeBudget::new(BudgetLimits::default())?;
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = codec::decode(&type_raw, codec::Limits::default(), &mut budget)?
        else {
            return Err("independent control type response is not GVA".into());
        };
        let item = format!("GGIO1$CO$SPCSO{index}");
        let object = ControlObject::new("simpleIOGenericIO", &item)?;
        let (layout, value_type) = Layout::from_type(object, model, &specification)?;
        assert!(matches!(value_type, TypeSpecification::Boolean));
        let raw = vector(name)?;
        let mut budget = DecodeBudget::new(BudgetLimits::default())?;
        let Pdu::Request { invoke_id, service } =
            codec::decode(&raw, codec::Limits::default(), &mut budget)?
        else {
            return Err("independent control request is not confirmed MMS".into());
        };
        let built = if phase == VectorPhase::Select {
            layout.select()?
        } else {
            let codec::Request::Write { values, .. } = service else {
                return Err("independent control request is not Write".into());
            };
            let [Data::Structure(fields)] = <[Data<'_>; 1]>::try_from(values)
                .map_err(|_| "independent control Write lacks one structure")?
            else {
                return Err("independent control Write value is not a structure".into());
            };
            let mut values = fields.into_iter();
            let value = values.next().ok_or("independent control lacks ctlVal")?;
            let origin = values.next().ok_or("independent control lacks origin")?;
            let control_number = values.next().ok_or("independent control lacks ctlNum")?;
            let timestamp = values.next().ok_or("independent control lacks T")?;
            let test = values.next().ok_or("independent control lacks Test")?;
            let Data::Structure(origin) = origin else {
                return Err("independent control origin is not a structure".into());
            };
            let [Data::Integer(category), Data::OctetString(identifier)] =
                <[Data<'_>; 2]>::try_from(origin)
                    .map_err(|_| "independent control origin is incomplete")?
            else {
                return Err("independent control origin fields have wrong types".into());
            };
            let Data::Unsigned(control_number) = control_number else {
                return Err("independent control number has wrong type".into());
            };
            let Data::UtcTime(timestamp) = timestamp else {
                return Err("independent control time has wrong type".into());
            };
            let Data::Boolean(test) = test else {
                return Err("independent control Test has wrong type".into());
            };
            let fields = ControlFields {
                value,
                origin: Origin {
                    category: u8::try_from(category)?,
                    identifier,
                },
                control_number: Some(u8::try_from(control_number)?),
                timestamp: ControlTimestamp::Utc(timestamp),
                test,
            };
            match phase {
                VectorPhase::Cancel => {
                    if values.next().is_some() {
                        return Err("Cancel has an unexpected Check field".into());
                    }
                    layout.cancel(fields)?
                }
                VectorPhase::SelectWithValue | VectorPhase::Operate => {
                    let Some(Data::BitString(check)) = values.next() else {
                        return Err("independent control Check has wrong type".into());
                    };
                    let bits = check.as_bits()?;
                    if bits.len() != 2 || values.next().is_some() {
                        return Err("independent control Check has wrong width".into());
                    }
                    layout.checked_write(
                        if phase == VectorPhase::SelectWithValue {
                            CheckedPhase::SelectWithValue
                        } else {
                            CheckedPhase::Operate
                        },
                        fields,
                        Checks {
                            synchronism: bits.bit(0) == Some(true),
                            interlocking: bits.bit(1) == Some(true),
                        },
                    )?
                }
                VectorPhase::Select => return Err("Select has a Write request".into()),
            }
        };
        let mut budget = DecodeBudget::new(BudgetLimits::default())?;
        let encoded = codec::encode_request(
            invoke_id,
            &built,
            codec::Limits::default(),
            EncodeLimits::default(),
            &mut budget,
        )?;
        // BER permits any nonzero octet for TRUE; the two encoders choose 0xff
        // and 0x01 respectively, so compare the decoded protocol values.
        let mut budget = DecodeBudget::new(BudgetLimits::default())?;
        let rebuilt = codec::decode(&encoded, codec::Limits::default(), &mut budget)?;
        let mut budget = DecodeBudget::new(BudgetLimits::default())?;
        let original = codec::decode(&raw, codec::Limits::default(), &mut budget)?;
        assert_eq!(rebuilt, original, "independent request differs: {name}");
    }
    Ok(())
}

#[test]
fn fixed_peer_edition_modes_preserve_command_termination_identity() -> TestResult {
    for edition in ["ed1", "ed2", "ed21"] {
        for (name, target) in [
            ("positive_direct_enhanced", "GGIO1$CO$SPCSO3$Oper"),
            ("positive_sbo_enhanced", "GGIO1$CO$SPCSO4$Oper"),
        ] {
            let raw = vector(&format!("{name}_{edition}"))?;
            let Some(ControlReport::CommandTermination {
                object,
                operate,
                error: None,
            }) = classify(&raw)?
            else {
                return Err("positive CommandTermination was not classified".into());
            };
            assert_eq!(object.domain, "simpleIOGenericIO");
            assert_eq!(object.item, target);
            assert_eq!(operate.origin.category, 3);
            assert_eq!(operate.origin.identifier.as_ref(), b"ng-gateway-lab");
            assert!(matches!(operate.control_value, Data::Boolean(true)));
            assert!(operate.control_number.is_some());
            assert!(matches!(
                operate.timestamp,
                ControlTimestamp::Utc(_) | ControlTimestamp::Binary(_)
            ));
            assert!(!operate.test);
            assert_eq!(operate.check.as_bits()?.len(), 2);
        }
        let raw = vector(&format!("negative_direct_response_{edition}"))?;
        let Some(ControlReport::ApplicationError(diagnosis)) = classify(&raw)? else {
            return Err("negative Operate response lacks LastApplError".into());
        };
        assert_eq!(
            diagnosis.object_reference,
            "simpleIOGenericIO/GGIO1$CO$SPCSO3$Oper"
        );
        assert_eq!(diagnosis.error, 3);
        assert_eq!(diagnosis.additional_cause, 10);
        let raw = vector(&format!("negative_sbo_enhanced_{edition}"))?;
        let Some(ControlReport::CommandTermination {
            object,
            operate,
            error: Some(error),
        }) = classify(&raw)?
        else {
            return Err("negative CommandTermination was not classified".into());
        };
        assert_eq!(object.domain, "simpleIOGenericIO");
        assert_eq!(object.item, "GGIO1$CO$SPCSO4$Oper");
        assert_eq!(
            error.object_reference,
            "simpleIOGenericIO/GGIO1$CO$SPCSO4$Oper"
        );
        assert_eq!(error.error, 3);
        assert_eq!(error.additional_cause, 10);
        assert_eq!(error.origin, operate.origin);
        assert_eq!(Some(error.control_number), operate.control_number);
        assert!(matches!(operate.control_value, Data::Boolean(false)));
    }
    Ok(())
}

#[test]
fn negative_termination_with_another_object_is_never_correlated() -> TestResult {
    let mut raw = vector("negative_sbo_enhanced_ed2")?;
    let needle = b"SPCSO4$Oper";
    let position = raw
        .windows(needle.len())
        .position(|bytes| bytes == needle)
        .ok_or("negative report has no control object")?;
    raw[position + 5] = b'3';
    assert!(classify(&raw).is_err());
    Ok(())
}

#[test]
fn negative_termination_with_another_control_number_is_never_correlated() -> TestResult {
    let raw = vector("negative_sbo_enhanced_ed2")?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Unconfirmed(mut information) =
        codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("negative vector is not InformationReport".into());
    };
    let AccessResult::Success(Data::Structure(fields)) = &mut information.results[0] else {
        return Err("negative vector lacks LastApplError".into());
    };
    fields[3] = Data::Unsigned(255);
    assert!(control::classify(information).is_err());
    Ok(())
}

#[test]
fn control_timestamp_and_optional_fields_follow_the_observed_wire_shape() -> TestResult {
    let raw = vector("positive_direct_enhanced_ed2")?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Unconfirmed(mut information) =
        codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("positive vector is not InformationReport".into());
    };
    let AccessResult::Success(Data::Structure(fields)) = &mut information.results[0] else {
        return Err("positive vector lacks Oper structure".into());
    };
    if !matches!(fields.get(2), Some(Data::Unsigned(_)))
        || !matches!(fields.get(3), Some(Data::UtcTime(_)))
    {
        return Err("independent Oper vector has an unexpected layout".into());
    }
    fields.remove(2);
    fields[2] = Data::BinaryTime(BinaryTime::TimeAndDate([0; 6]));
    fields.insert(1, Data::UtcTime([0; 8]));
    let Some(ControlReport::CommandTermination { operate, .. }) = control::classify(information)?
    else {
        return Err("online-shape variant was not classified".into());
    };
    assert_eq!(operate.operate_time, Some(ControlTimestamp::Utc([0; 8])));
    assert_eq!(operate.control_number, None);
    assert_eq!(operate.timestamp, ControlTimestamp::Binary([0; 6]));

    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Unconfirmed(mut information) =
        codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("positive vector is not InformationReport".into());
    };
    let AccessResult::Success(Data::Structure(fields)) = &mut information.results[0] else {
        return Err("positive vector lacks Oper structure".into());
    };
    fields[3] = Data::BinaryTime(BinaryTime::TimeOnly([0; 4]));
    assert!(control::classify(information).is_err());
    Ok(())
}

#[test]
fn rcb_and_unknown_unconfirmed_forms_are_not_control_terminations() -> TestResult {
    let rcb = InformationReport {
        access: VariableAccess::Named(ObjectName::Vmd(Cow::Borrowed("RPT"))),
        results: vec![AccessResult::Success(Data::VisibleString(Cow::Borrowed(
            "report",
        )))],
    };
    assert!(control::classify(rcb)?.is_none());
    let unknown = InformationReport {
        access: VariableAccess::Explicit(
            vec![ObjectName::Vmd(Cow::Borrowed("Unrelated"))]
                .into_iter()
                .map(Into::into)
                .collect(),
        ),
        results: vec![AccessResult::Success(Data::Boolean(true))],
    };
    assert!(control::classify(unknown).is_err());
    Ok(())
}
