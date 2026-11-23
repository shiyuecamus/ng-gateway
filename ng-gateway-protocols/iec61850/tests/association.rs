use ng_proto_iec61850::{
    acse::{codec as acse, machine as association},
    asn1::{DecodeBudget, EmbeddedValue, Limits as BudgetLimits, ObjectIdentifier},
    ber::{Class, EncodeLimits, LengthForm, Tag, Writer},
    error::ProtocolError,
    presentation::{codec as presentation, machine as context},
};
use std::borrow::Cow;

fn vector(name: &str) -> Vec<u8> {
    let encoded = include_str!("fixtures/association_vectors.txt")
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .expect("independent vector exists");
    encoded
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).expect("hex is ASCII"), 16)
                .expect("fixture is hexadecimal")
        })
        .collect()
}
fn budget() -> Result<DecodeBudget, ProtocolError> {
    DecodeBudget::new(BudgetLimits::default())
}
fn app() -> Result<ObjectIdentifier<'static>, ProtocolError> {
    ObjectIdentifier::new(&[0x2a, 0x03])
}
fn request() -> Result<acse::AssociateRequest<'static>, ProtocolError> {
    Ok(acse::AssociateRequest {
        version_one: true,
        application_context: app()?,
        called: acse::EntityName::default(),
        calling: acse::EntityName::default(),
        implementation_information: None,
        information: Vec::new(),
    })
}
fn response() -> Result<acse::AssociateResponse<'static>, ProtocolError> {
    Ok(acse::AssociateResponse {
        application_context: app()?,
        result: acse::AssociateResult::Accepted,
        diagnostic: acse::Diagnostic::User(0),
        responding: acse::EntityName::default(),
        implementation_information: None,
        information: Vec::new(),
    })
}
fn release() -> acse::Release<'static> {
    acse::Release {
        reason: Some(1),
        information: Vec::new(),
    }
}

#[test]
fn independent_acse_vectors_and_constructed_indefinite_values_round_trip(
) -> Result<(), ProtocolError> {
    for name in [
        "aarq",
        "aarq_external",
        "aare",
        "aare_rejected",
        "rlrq",
        "rlre",
        "abrt",
    ] {
        let bytes = vector(name);
        let decoded = acse::decode(&bytes, acse::Limits::default(), &mut budget()?)?;
        assert_eq!(
            acse::encode(
                &decoded,
                acse::Limits::default(),
                EncodeLimits::default(),
                &mut budget()?
            )?
            .as_ref(),
            bytes
        );
    }
    let indefinite = vector("aarq_outer_indefinite");
    let decoded = acse::decode(&indefinite, acse::Limits::default(), &mut budget()?)?;
    assert_eq!(
        acse::encode(
            &decoded,
            acse::Limits::default(),
            EncodeLimits::default(),
            &mut budget()?
        )?
        .as_ref(),
        vector("aarq_external")
    );
    assert!(matches!(
        acse::decode(
            &vector("pyasn1_061_invalid_aarq_indefinite"),
            acse::Limits::default(),
            &mut budget()?
        ),
        Err(ProtocolError::TrailingData { .. })
    ));
    Ok(())
}
#[test]
fn acse_extensions_are_ignored_only_in_aarq_and_required_security_is_not_ignored(
) -> Result<(), ProtocolError> {
    let mut aarq = vector("aarq");
    aarq.extend([0x8e, 1, 0]);
    aarq[1] += 3;
    assert!(matches!(
        acse::decode(&aarq, acse::Limits::default(), &mut budget()?)?,
        acse::Apdu::AssociateRequest(_)
    ));
    let mut aare = vector("aare");
    aare.extend([0x8e, 1, 0]);
    aare[1] += 3;
    assert!(matches!(
        acse::decode(&aare, acse::Limits::default(), &mut budget()?),
        Err(ProtocolError::InvalidSchema {
            layer: "ACSE",
            reason: "unknown AARE field"
        })
    ));
    let mut authenticated = vector("aarq");
    authenticated.extend([0x8a, 2, 7, 0x80]);
    authenticated[1] += 4;
    assert!(matches!(
        acse::decode(&authenticated, acse::Limits::default(), &mut budget()?),
        Err(ProtocolError::UnsupportedAssociation {
            feature: "authentication functional unit",
            ..
        })
    ));
    let duplicate = [0x60, 12, 0xa1, 4, 6, 2, 0x2a, 3, 0xa1, 4, 6, 2, 0x2a, 3];
    assert!(matches!(
        acse::decode(&duplicate, acse::Limits::default(), &mut budget()?),
        Err(ProtocolError::InvalidValue(
            "duplicate or out-of-order SEQUENCE field"
        ))
    ));
    let primitive_explicit = [0x60, 6, 0x81, 4, 6, 2, 0x2a, 3];
    assert!(matches!(
        acse::decode(&primitive_explicit, acse::Limits::default(), &mut budget()?),
        Err(ProtocolError::InvalidValue(
            "explicit field must contain exactly one value"
        ))
    ));
    Ok(())
}
#[test]
fn external_constructed_strings_normalize_with_cumulative_allocation_limits(
) -> Result<(), ProtocolError> {
    // AARQ -> EXTERNAL -> implicit constructed OCTET STRING, segmented as X.690 §8.7.
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.constructed(
        Tag::new(Class::Application, true, 0),
        LengthForm::Indefinite,
        |w| {
            w.constructed(
                Tag::new(Class::Context, true, 1),
                LengthForm::Definite,
                |w| w.primitive(Tag::new(Class::Universal, false, 6), &[0x2a, 3]),
            )?;
            w.constructed(
                Tag::new(Class::Context, true, 30),
                LengthForm::Definite,
                |w| {
                    w.constructed(
                        Tag::new(Class::Universal, true, 8),
                        LengthForm::Definite,
                        |w| {
                            w.constructed(
                                Tag::new(Class::Context, true, 1),
                                LengthForm::Indefinite,
                                |w| {
                                    w.primitive(Tag::new(Class::Universal, false, 4), b"ab")?;
                                    w.primitive(Tag::new(Class::Universal, false, 4), b"cd")
                                },
                            )
                        },
                    )
                },
            )
        },
    )?;
    let bytes = writer.finish()?;
    let acse::Apdu::AssociateRequest(decoded) =
        acse::decode(&bytes, acse::Limits::default(), &mut budget()?)?
    else {
        panic!("expected AARQ");
    };
    assert!(
        matches!(&decoded.information[0].encoding, EmbeddedValue::Octets(Cow::Owned(bytes)) if bytes == b"abcd")
    );
    let mut restricted = DecodeBudget::new(BudgetLimits {
        max_allocation_bytes: 0,
        ..BudgetLimits::default()
    })?;
    assert!(matches!(
        acse::decode(&bytes, acse::Limits::default(), &mut restricted),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 schema allocation",
            limit: 0
        })
    ));
    Ok(())
}
#[test]
fn presentation_vectors_preserve_set_sequence_mapping_and_embedded_acse(
) -> Result<(), ProtocolError> {
    for (name, service) in [
        ("cp", presentation::Service::ConnectRequest),
        ("cpa", presentation::Service::ConnectAccepted),
        ("cpr_provider", presentation::Service::ConnectRejected),
        (
            "fully_encoded",
            presentation::Service::Data { simple: false },
        ),
    ] {
        let bytes = vector(name);
        let decoded = presentation::decode(
            &bytes,
            service,
            presentation::Limits::default(),
            &mut budget()?,
        )?;
        assert_eq!(
            presentation::encode(
                &decoded,
                service,
                presentation::Limits::default(),
                EncodeLimits::default(),
                &mut budget()?
            )?
            .as_ref(),
            bytes
        );
    }
    let bytes = vector("cp_indefinite");
    let mut shared = budget()?;
    let presentation::Ppdu::ConnectRequest(mut cp) = presentation::decode(
        &bytes,
        presentation::Service::ConnectRequest,
        presentation::Limits::default(),
        &mut shared,
    )?
    else {
        panic!("CP");
    };
    let Some(presentation::UserData::Fully(mut values)) = cp.user_data.take() else {
        panic!("full CP data");
    };
    let EmbeddedValue::SingleAsn1(apdu) = values.remove(0).value else {
        panic!("embedded ASN.1");
    };
    let before = shared.ber_usage();
    assert!(matches!(
        acse::decode_element(apdu, acse::Limits::default(), &mut shared)?,
        acse::Apdu::AssociateRequest(_)
    ));
    assert_eq!(
        shared.ber_usage(),
        before,
        "embedded schemas must not re-admit or reset the source"
    );
    let invalid = vector("cpr_provider");
    assert!(matches!(
        presentation::decode(
            &invalid,
            presentation::Service::ConnectAccepted,
            presentation::Limits::default(),
            &mut budget()?
        ),
        Err(ProtocolError::InvalidValue("unexpected ASN.1 tag"))
    ));
    Ok(())
}
#[test]
fn presentation_result_count_transfer_and_context_references_are_not_guessed(
) -> Result<(), ProtocolError> {
    let bytes = vector("cp");
    let cpa_bytes = vector("cpa");
    let presentation::Ppdu::ConnectRequest(cp) = presentation::decode(
        &bytes,
        presentation::Service::ConnectRequest,
        presentation::Limits::default(),
        &mut budget()?,
    )?
    else {
        panic!("CP");
    };
    for wrong_syntax in [false, true] {
        let mut machine =
            context::Presentation::new(context::Role::Initiator, context::Limits::default(), 0)?;
        machine.propose(&cp, false, 0)?;
        let presentation::Ppdu::ConnectAccept(mut cpa) = presentation::decode(
            &cpa_bytes,
            presentation::Service::ConnectAccepted,
            presentation::Limits::default(),
            &mut budget()?,
        )?
        else {
            panic!("CPA");
        };
        if wrong_syntax {
            cpa.results[0] =
                presentation::ContextResult::Accepted(ObjectIdentifier::new(&[0x2a, 4])?);
        } else {
            cpa.results.pop();
        }
        assert!(matches!(
            machine.accept(&cpa, true, 1),
            Err(ProtocolError::InvalidSchema {
                layer: "Presentation",
                ..
            })
        ));
        assert_eq!(machine.state(), context::State::Closed);
    }
    let mut machine =
        context::Presentation::new(context::Role::Initiator, context::Limits::default(), 0)?;
    machine.propose(&cp, false, 0)?;
    let presentation::Ppdu::ConnectAccept(cpa) = presentation::decode(
        &cpa_bytes,
        presentation::Service::ConnectAccepted,
        presentation::Limits::default(),
        &mut budget()?,
    )?
    else {
        panic!("CPA");
    };
    machine.accept(&cpa, true, 1)?;
    assert_eq!(
        machine
            .contexts()
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    let unknown = presentation::UserData::Fully(vec![presentation::Pdv {
        context_id: 7,
        transfer_syntax: None,
        value: EmbeddedValue::Octets(Cow::Borrowed(b"unknown")),
    }]);
    assert!(matches!(
        machine.validate_user_data(&unknown, 2),
        Err(ProtocolError::InvalidSchema {
            reason: "PDV context is not in the DCS",
            ..
        })
    ));
    assert!(matches!(
        machine.validate_user_data(&presentation::UserData::Simple(Cow::Borrowed(b"raw")), 2),
        Err(ProtocolError::InvalidSchema {
            reason: "simple encoding without exactly one kernel context",
            ..
        })
    ));
    Ok(())
}
fn establish(role: association::Role) -> Result<association::Association, ProtocolError> {
    let mut machine = association::Association::new(role, association::Limits::default(), 0)?;
    let request = request()?;
    let response = response()?;
    if role == association::Role::Initiator {
        machine.step(association::Input::Associate(&request), 0)?;
        machine.step(
            association::Input::ConnectConfirmation {
                result: association::ConnectResult::Accepted,
                response: Some(&response),
            },
            1,
        )?;
    } else {
        machine.step(association::Input::ConnectIndication(&request), 0)?;
        machine.step(association::Input::AssociateResponse(&response), 1)?;
    }
    assert_eq!(machine.state(), association::State::Associated);
    Ok(machine)
}
#[test]
fn acse_acceptance_requires_matching_presentation_result_and_application_context(
) -> Result<(), ProtocolError> {
    let request = request()?;
    let mut response = response()?;
    for mismatched_context in [false, true] {
        let mut machine = association::Association::new(
            association::Role::Initiator,
            association::Limits::default(),
            0,
        )?;
        machine.step(association::Input::Associate(&request), 0)?;
        let result = if mismatched_context {
            response.application_context = ObjectIdentifier::new(&[0x2a, 4])?;
            association::ConnectResult::Accepted
        } else {
            association::ConnectResult::UserRejected
        };
        let outcome = machine.step(
            association::Input::ConnectConfirmation {
                result,
                response: Some(&response),
            },
            1,
        )?;
        assert!(matches!(
            outcome.outgoing,
            Some(association::Outgoing::ProviderAbort)
        ));
        assert!(matches!(
            outcome.protocol_error,
            Some(ProtocolError::InvalidSchema { layer: "ACSE", .. })
        ));
        assert_eq!(machine.state(), association::State::Closed);
    }
    Ok(())
}
#[test]
fn release_collision_initiator_responds_first_and_reason_is_not_a_result(
) -> Result<(), ProtocolError> {
    let mut initiator = establish(association::Role::Initiator)?;
    let mut responder = establish(association::Role::Responder)?;
    let release = release();
    for machine in [&mut initiator, &mut responder] {
        machine.step(association::Input::Release(&release), 2)?;
        machine.step(association::Input::ReleaseIndication(&release), 3)?;
    }
    assert!(matches!(
        responder.step(association::Input::AcceptRelease(&release), 4),
        Err(ProtocolError::InvalidSchema {
            reason: "local primitive not legal in this state",
            ..
        })
    ));
    initiator.step(association::Input::AcceptRelease(&release), 4)?;
    responder.step(
        association::Input::ReleaseConfirmation {
            affirmative: true,
            response: &release,
        },
        5,
    )?;
    assert_eq!(
        responder.state(),
        association::State::CollisionResponderAwaitResponse
    );
    responder.step(association::Input::AcceptRelease(&release), 6)?;
    initiator.step(
        association::Input::ReleaseConfirmation {
            affirmative: true,
            response: &release,
        },
        7,
    )?;
    assert_eq!(initiator.state(), association::State::Closed);
    assert_eq!(responder.state(), association::State::Closed);
    Ok(())
}
#[test]
fn time_and_cumulative_schema_budgets_are_explicit() -> Result<(), ProtocolError> {
    let request = request()?;
    let mut machine = association::Association::new(
        association::Role::Initiator,
        association::Limits::default(),
        10,
    )?;
    assert!(matches!(
        machine.step(association::Input::Associate(&request), 9),
        Err(ProtocolError::NonMonotonicTime)
    ));
    assert!(matches!(
        machine.step(association::Input::Associate(&request), u64::MAX),
        Err(ProtocolError::DeadlineOverflow)
    ));
    let mut machine = association::Association::new(
        association::Role::Initiator,
        association::Limits::default(),
        0,
    )?;
    machine.step(association::Input::Associate(&request), 0)?;
    let outcome = machine.step(association::Input::Tick, 10000)?;
    assert_eq!(machine.state(), association::State::Closed);
    assert!(outcome.protocol_error.is_some());
    let bytes = vector("cp");
    let mut restricted = DecodeBudget::new(BudgetLimits {
        max_work: 0,
        ..BudgetLimits::default()
    })?;
    assert!(matches!(
        presentation::decode(
            &bytes,
            presentation::Service::ConnectRequest,
            presentation::Limits::default(),
            &mut restricted
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 schema work",
            limit: 0
        })
    ));
    let mut restricted = DecodeBudget::new(BudgetLimits {
        max_items: 2,
        ..BudgetLimits::default()
    })?;
    assert!(matches!(
        presentation::decode(
            &bytes,
            presentation::Service::ConnectRequest,
            presentation::Limits::default(),
            &mut restricted
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 schema items",
            limit: 2
        })
    ));
    Ok(())
}

#[test]
fn constructed_bit_strings_and_graphic_strings_use_the_standard_segment_tags(
) -> Result<(), ProtocolError> {
    // AARQ's version is an implicitly tagged constructed BIT STRING; only
    // universal BIT STRING segments may occur inside it (X.690 §8.6.4.1).
    let aarq = [
        0x60, 14, 0xa0, 0x80, 3, 2, 7, 0x80, 0, 0, 0xa1, 4, 6, 2, 0x2a, 3,
    ];
    let acse::Apdu::AssociateRequest(request) =
        acse::decode(&aarq, acse::Limits::default(), &mut budget()?)?
    else {
        panic!("AARQ");
    };
    assert!(request.version_one);
    let invalid_nonfinal = [
        0x60, 17, 0xa0, 0x80, 3, 2, 7, 0x80, 3, 1, 0, 0, 0, 0xa1, 4, 6, 2, 0x2a, 3,
    ];
    assert!(matches!(
        acse::decode(&invalid_nonfinal, acse::Limits::default(), &mut budget()?),
        Err(ProtocolError::InvalidValue(
            "nonfinal BIT STRING segment has unused bits"
        ))
    ));
    // GraphicString construction uses OCTET STRING segments, not GraphicString
    // segment tags: X.690 (12/1997) §8.20.3 and its §8.20.5.4 example.
    let graphic = [
        0x60, 16, 0xa1, 4, 6, 2, 0x2a, 3, 0xbd, 0x80, 4, 2, b'o', b'k', 4, 0, 0, 0,
    ];
    let acse::Apdu::AssociateRequest(request) =
        acse::decode(&graphic, acse::Limits::default(), &mut budget()?)?
    else {
        panic!("AARQ");
    };
    assert_eq!(
        request.implementation_information.as_deref(),
        Some(b"ok".as_slice())
    );
    Ok(())
}
#[test]
fn presentation_set_order_is_free_but_sequence_order_is_not() -> Result<(), ProtocolError> {
    let original = vector("cp");
    let mut swapped = vec![original[0], original[1]];
    swapped.extend_from_slice(&original[7..]);
    swapped.extend_from_slice(&original[2..7]);
    assert!(matches!(
        presentation::decode(
            &swapped,
            presentation::Service::ConnectRequest,
            presentation::Limits::default(),
            &mut budget()?
        )?,
        presentation::Ppdu::ConnectRequest(_)
    ));
    let mut with_extension = original.clone();
    with_extension.extend([0x9f, 0x20, 1, 0]);
    with_extension[1] += 4;
    assert!(matches!(
        presentation::decode(
            &with_extension,
            presentation::Service::ConnectRequest,
            presentation::Limits::default(),
            &mut budget()?
        )?,
        presentation::Ppdu::ConnectRequest(_)
    ));
    let mut duplicated = original;
    duplicated.extend_from_slice(&[0xa0, 3, 0x80, 1, 1]);
    duplicated[1] += 5;
    assert!(matches!(
        presentation::decode(
            &duplicated,
            presentation::Service::ConnectRequest,
            presentation::Limits::default(),
            &mut budget()?
        ),
        Err(ProtocolError::InvalidSchema {
            reason: "duplicate mode-selector",
            ..
        })
    ));
    Ok(())
}
#[test]
fn truncated_association_vectors_never_produce_a_partial_apdu() -> Result<(), ProtocolError> {
    for name in ["aarq_external", "aare", "aarq_outer_indefinite"] {
        let bytes = vector(name);
        for end in 0..bytes.len() {
            assert!(
                matches!(
                    acse::decode(&bytes[..end], acse::Limits::default(), &mut budget()?),
                    Err(ProtocolError::Truncated { .. })
                ),
                "{name} prefix {end}"
            );
        }
    }
    let bytes = vector("cp");
    for end in 0..bytes.len() {
        assert!(
            matches!(
                presentation::decode(
                    &bytes[..end],
                    presentation::Service::ConnectRequest,
                    presentation::Limits::default(),
                    &mut budget()?
                ),
                Err(ProtocolError::Truncated { .. })
            ),
            "CP prefix {end}"
        );
    }
    let mut restricted = DecodeBudget::new(BudgetLimits {
        ber: ng_proto_iec61850::ber::Limits {
            max_input_bytes: bytes.len(),
            ..Default::default()
        },
        ..Default::default()
    })?;
    presentation::decode(
        &bytes,
        presentation::Service::ConnectRequest,
        presentation::Limits::default(),
        &mut restricted,
    )?;
    assert!(matches!(
        presentation::decode(
            &bytes,
            presentation::Service::ConnectRequest,
            presentation::Limits::default(),
            &mut restricted
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "BER input bytes",
            ..
        })
    ));
    Ok(())
}
#[test]
fn single_context_requires_raw_simple_data_and_state_memory_is_bounded() -> Result<(), ProtocolError>
{
    let mut cp = presentation::ConnectRequest {
        version_one: true,
        calling_selector: None,
        called_selector: None,
        contexts: vec![presentation::Context {
            id: 1,
            abstract_syntax: app()?,
            transfer_syntaxes: vec![ObjectIdentifier::new(&[0x51, 1])?],
        }],
        user_session_requirements: None,
        user_data: None,
    };
    let mut limited = context::Presentation::new(
        context::Role::Initiator,
        context::Limits {
            max_retained_bytes: 1,
            ..Default::default()
        },
        0,
    )?;
    assert!(matches!(
        limited.propose(&cp, false, 0),
        Err(ProtocolError::LimitExceeded {
            resource: "Presentation retained bytes",
            limit: 1
        })
    ));
    assert_eq!(limited.state(), context::State::Idle);
    let mut machine =
        context::Presentation::new(context::Role::Initiator, context::Limits::default(), 0)?;
    machine.propose(&cp, false, 0)?;
    let response = presentation::ConnectAccept {
        responding_selector: None,
        results: vec![presentation::ContextResult::Accepted(
            ObjectIdentifier::new(&[0x51, 1])?,
        )],
        user_session_requirements: None,
        user_data: Some(presentation::UserData::Simple(Cow::Borrowed(b"raw"))),
    };
    machine.accept(&response, true, 1)?;
    assert!(machine.uses_simple_encoding());
    let raw = presentation::Ppdu::Data(presentation::UserData::Simple(Cow::Borrowed(b"raw")));
    assert_eq!(
        presentation::encode(
            &raw,
            presentation::Service::Data { simple: true },
            presentation::Limits::default(),
            EncodeLimits::default(),
            &mut budget()?
        )?
        .as_ref(),
        b"raw"
    );
    cp.contexts[0]
        .transfer_syntaxes
        .push(ObjectIdentifier::new(&[0x51, 2])?);
    cp.user_data = Some(presentation::UserData::Fully(vec![presentation::Pdv {
        context_id: 1,
        transfer_syntax: None,
        value: EmbeddedValue::Octets(Cow::Borrowed(b"raw")),
    }]));
    let mut machine =
        context::Presentation::new(context::Role::Initiator, context::Limits::default(), 0)?;
    assert!(matches!(
        machine.propose(&cp, false, 0),
        Err(ProtocolError::InvalidSchema {
            reason: "CP PDV requires transfer-syntax-name for a multiple-syntax proposal",
            ..
        })
    ));
    Ok(())
}

#[test]
fn no_common_acse_version_is_a_provider_rejection_without_user_association_indication(
) -> Result<(), ProtocolError> {
    let mut request = request()?;
    request.version_one = false;
    let mut machine = association::Association::new(
        association::Role::Responder,
        association::Limits::default(),
        0,
    )?;
    let outcome = machine.step(association::Input::ConnectIndication(&request), 0)?;
    assert!(
        matches!(outcome.outgoing, Some(association::Outgoing::RejectNoCommonVersion(context)) if context == &app()?)
    );
    assert!(outcome.indication.is_none());
    assert_eq!(machine.state(), association::State::Closed);
    Ok(())
}
