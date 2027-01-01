use ber::{BitString, DecodeBudget as BerDecodeBudget, Limits};
use bytes::Bytes;
use codec::{InformationReport, Limits as CodecLimits, ServiceError};
use data::Limits as DataLimits;
use initiate::{CallingCapabilities, Limits as InitiateLimits, ParameterCbb, Service};
use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as BudgetLimits},
    ber::{self, Class, Element, EncodeLimits, LengthForm, Reader, Tag, Value, Writer},
    error::ProtocolError,
    mms::{
        codec::{
            self, ObjectClass, ObjectName, ObjectScope, Pdu, Request, Response, TypeSpecification,
            VariableAccess, WriteResult,
        },
        data::{self, AccessError, AccessResult, Data, FloatingPoint},
        initiate::{self, Negotiated, NegotiationLimits},
        owner::{
            self, ReceiveOutcome, RequestOwner, Retirement, RetirementReason, WriteCompletion,
        },
    },
    presentation::{
        codec::{
            self as presentation, Limits as PresentationLimits, Ppdu,
            Service as PresentationService,
        },
        machine::{Limits as ContextLimits, Presentation, Role},
    },
};
use owner::{Error as OwnerError, Limits as OwnerLimits, State, Ticket};
use std::{borrow::Cow, error::Error as StdError, str as std_str};

const CAPTURE: &str = include_str!("fixtures/mms_peer_vectors.txt");
const R1_CAPTURE: &str = include_str!("fixtures/mms_peer_r1_vectors.txt");
fn hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std_str::from_utf8(pair).expect("fixture ASCII"), 16)
                .expect("fixture hex")
        })
        .collect()
}
fn vector(source: &str, name: &str) -> Vec<u8> {
    hex(source
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .expect("fixture exists"))
}
fn peer(name: &str) -> Vec<u8> {
    vector(CAPTURE, name)
}
fn r1_peer(name: &str) -> Vec<u8> {
    vector(R1_CAPTURE, name)
}
fn budget() -> Result<DecodeBudget, ProtocolError> {
    DecodeBudget::new(BudgetLimits::default())
}
fn parse(bytes: &[u8]) -> Result<Element<'_>, ProtocolError> {
    let mut b = BerDecodeBudget::new(Limits::default())?;
    let mut r = Reader::new(bytes, &mut b)?;
    let el = r
        .read()?
        .ok_or(ProtocolError::InvalidMms("test empty input"))?;
    r.finish()?;
    Ok(el)
}
fn response_with_id(name: &str, id: u32) -> Result<Vec<u8>, ProtocolError> {
    let bytes = peer(name);
    let root = parse(&bytes)?;
    let Value::Constructed(fields) = root.value else {
        panic!("response sequence");
    };
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.constructed(
        Tag::new(Class::Context, true, 1),
        LengthForm::Definite,
        |w| {
            w.unsigned_u64(Tag::new(Class::Universal, false, 2), u64::from(id))?;
            w.element(&fields[1])
        },
    )?;
    Ok(writer.finish()?.to_vec())
}
fn negotiated(window: i16) -> Result<Negotiated, ProtocolError> {
    let a = peer("initiate_request");
    let b = peer("initiate_response");
    let proposal = initiate::decode(&a, InitiateLimits::default(), &mut budget()?)?;
    let mut response = initiate::decode(&b, InitiateLimits::default(), &mut budget()?)?;
    response.max_outstanding_calling = window;
    Negotiated::from_response(&proposal, &response, NegotiationLimits::default())
}
fn make_owner(window: i16) -> Result<RequestOwner, OwnerError> {
    RequestOwner::new(
        17,
        OwnerLimits {
            retired_response_grace_ms: 20,
            ..Default::default()
        },
        negotiated(window)?,
        CodecLimits::default(),
        0,
    )
}
fn read() -> Request<'static> {
    Request::Read {
        specification_with_result: false,
        access: VariableAccess::Explicit(
            vec![ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Borrowed("LLN0$ST$Mod"),
            }]
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
    }
}

#[test]
fn independent_named_list_and_write_vectors_preserve_each_mms_outcome() -> Result<(), ProtocolError>
{
    for name in [
        "dataset_directory_request",
        "dataset_read_request",
        "dataset_read_with_specification_request",
        "write_config_request",
        "write_rejected_request",
    ] {
        let bytes = r1_peer(name);
        let Pdu::Request { invoke_id, service } =
            codec::decode(&bytes, CodecLimits::default(), &mut budget()?)?
        else {
            panic!("fixture must be a confirmed request: {name}");
        };
        let encoded = codec::encode_request(
            invoke_id,
            &service,
            CodecLimits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        if name == "dataset_read_with_specification_request" {
            // X.690 BER allows any nonzero TRUE octet. The reference peer uses
            // 0x01, while this encoder emits 0xff; both identify the same request.
            assert_eq!(
                codec::decode(&encoded, CodecLimits::default(), &mut budget()?)?,
                Pdu::Request { invoke_id, service },
            );
        } else {
            assert_eq!(encoded.as_ref(), bytes, "{name}");
        }
    }
    assert!(matches!(
        codec::decode(
            &r1_peer("dataset_directory_response"),
            CodecLimits::default(),
            &mut budget()?,
        )?,
        Pdu::Response {
            service: Response::GetNamedVariableListAttributes {
                deletable: false,
                variables,
            },
            ..
        } if variables.len() == 3
    ));
    assert!(matches!(
        codec::decode(
            &r1_peer("dataset_directory_response"),
            CodecLimits {
                max_variables: 1,
                max_named_list_members: 3,
                ..CodecLimits::default()
            },
            &mut budget()?,
        )?,
        Pdu::Response {
            service: Response::GetNamedVariableListAttributes { variables, .. },
            ..
        } if variables.len() == 3
    ));
    assert!(matches!(
        codec::decode(
            &r1_peer("dataset_directory_response"),
            CodecLimits {
                max_named_list_members: 2,
                ..CodecLimits::default()
            },
            &mut budget()?,
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "MMS named-list members",
            limit: 2,
        })
    ));
    assert!(matches!(
        codec::decode(
            &r1_peer("dataset_read_request"),
            CodecLimits::default(),
            &mut budget()?,
        )?,
        Pdu::Request {
            service: Request::Read {
                access: VariableAccess::Named(ObjectName::Domain { .. }),
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        codec::decode(
            &r1_peer("dataset_read_response"),
            CodecLimits::default(),
            &mut budget()?,
        )?,
        Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } if results.len() == 3
    ));
    assert!(matches!(
        codec::decode(
            &r1_peer("dataset_read_with_specification_response"),
            CodecLimits::default(),
            &mut budget()?,
        )?,
        Pdu::Response {
            service: Response::Read {
                access: Some(VariableAccess::Named(ObjectName::Domain { domain, item })),
                results,
            },
            ..
        } if domain == "SampleIEDDevice1" && item == "LLN0$dataset1" && results.len() == 3
    ));
    assert!(matches!(
        codec::decode(
            &r1_peer("write_config_response"),
            CodecLimits::default(),
            &mut budget()?,
        )?,
        Pdu::Response {
            service: Response::Write { results },
            ..
        } if results == [WriteResult::Success]
    ));
    assert!(matches!(
        codec::decode(
            &r1_peer("write_rejected_response"),
            CodecLimits::default(),
            &mut budget()?,
        )?,
        Pdu::Response {
            service: Response::Write { results },
            ..
        } if results == [WriteResult::Failure(AccessError::TypeInconsistent)]
    ));
    for name in [
        "information_report_ed1",
        "information_report",
        "information_report_ed21",
    ] {
        assert!(matches!(
            codec::decode(&r1_peer(name), CodecLimits::default(), &mut budget()?)?,
            Pdu::Unconfirmed(InformationReport {
                access: VariableAccess::Named(ObjectName::Vmd(report_name)),
                results,
            }) if report_name == "RPT" && results.len() > 5
        ));
    }
    Ok(())
}

#[test]
fn unsolicited_information_report_does_not_consume_a_pending_write() -> Result<(), OwnerError> {
    let request_bytes = r1_peer("write_config_request");
    let Pdu::Request {
        service: request, ..
    } = codec::decode(&request_bytes, CodecLimits::default(), &mut budget()?)?
    else {
        panic!("captured Write request");
    };
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&request, 100, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    assert_eq!(owner.written(ticket, 2)?, WriteCompletion::AwaitingResponse);

    let report = r1_peer("information_report");
    let ReceiveOutcome::Unconfirmed(frame) = owner.receive(17, budget()?.standalone(&report), 3)?
    else {
        return Err(OwnerError::Protocol(ProtocolError::InvalidMms(
            "captured report was not delivered as unconfirmed",
        )));
    };
    assert_eq!(frame.raw(), report.as_slice());
    assert!(matches!(
        frame.report(),
        InformationReport {
            access: VariableAccess::Named(ObjectName::Vmd(name)),
            results,
        } if name == "RPT" && results.len() > 5
    ));
    assert_eq!(owner.outstanding_count(), 1);

    let response = r1_peer("write_config_response");
    let root = parse(&response)?;
    let Value::Constructed(fields) = root.value else {
        panic!("captured Write response");
    };
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.constructed(
        Tag::new(Class::Context, true, 1),
        LengthForm::Definite,
        |writer| {
            writer.unsigned_u64(
                Tag::new(Class::Universal, false, 2),
                u64::from(ticket.invoke_id),
            )?;
            writer.element(&fields[1])
        },
    )?;
    let response = writer.finish()?;
    assert!(matches!(
        owner.receive(17,budget()?.standalone(&response),4)?,
        ReceiveOutcome::Matched {
            ticket: actual,
            pdu: Pdu::Response {
                service: Response::Write { results },
                ..
            },
        } if actual == ticket && results == [WriteResult::Success]
    ));
    assert_eq!(owner.outstanding_count(), 0);
    Ok(())
}
fn established_contexts() -> Result<Presentation, ProtocolError> {
    let cases = include_str!("fixtures/association_vectors.txt");
    let cp = vector(cases, "cp");
    let cpa = vector(cases, "cpa");
    let Ppdu::ConnectRequest(offer) = presentation::decode(
        &cp,
        PresentationService::ConnectRequest,
        PresentationLimits::default(),
        &mut budget()?,
    )?
    else {
        return Err(ProtocolError::InvalidValue("missing CP"));
    };
    let Ppdu::ConnectAccept(accepted) = presentation::decode(
        &cpa,
        PresentationService::ConnectAccepted,
        PresentationLimits::default(),
        &mut budget()?,
    )?
    else {
        return Err(ProtocolError::InvalidValue("missing CPA"));
    };
    let mut session = Presentation::new(Role::Initiator, ContextLimits::default(), 0)?;
    session.propose(&offer, false, 0)?;
    session.accept(&accepted, true, 1)?;
    Ok(session)
}

#[test]
fn presented_input_rejects_foreign_context_truncation_and_exhausted_work(
) -> Result<(), ProtocolError> {
    let input = directory_payload(3, LengthForm::Definite)?;
    let mut session = established_contexts()?;
    let mut reference = link_budget()?;
    let stored = session.receive_single(&input, 3, 2, &mut reference)?;
    assert!(stored.as_ref().len() > 62000);
    let work = reference.ber_usage().work;
    for context in [1, 7] {
        let frame = directory_payload(context, LengthForm::Definite)?;
        assert!(session
            .receive_single(&frame, 3, 3, &mut link_budget()?)
            .is_err());
    }
    assert!(session
        .receive_single(&input[..input.len() - 1], 3, 4, &mut link_budget()?)
        .is_err());
    let mut short = DecodeBudget::new(BudgetLimits {
        ber: Limits {
            max_work: work - 1,
            ..Default::default()
        },
        ..Default::default()
    })?;
    assert!(matches!(
        session.receive_single(&input, 3, 5, &mut short),
        Err(ProtocolError::LimitExceeded {
            resource: "BER work",
            ..
        })
    ));
    assert_eq!(short.ber_usage().input_bytes, input.len());
    Ok(())
}

/// A GetNameList response with node cardinality and lengths representative
/// of one 65k negotiated page of the independent structured MX station.
fn directory_payload(context: i128, form: LengthForm) -> Result<Bytes, ProtocolError> {
    let mut writer = Writer::new(EncodeLimits::default())?;
    let integer = Tag::new(Class::Universal, false, 2);
    writer.constructed(Tag::new(Class::Application, true, 1), form, |writer| {
        writer.constructed(Tag::new(Class::Universal, true, 16), form, |writer| {
            writer.integer_i128(integer, context)?;
            writer.constructed(Tag::new(Class::Context, true, 0), form, |writer| {
                writer.constructed(Tag::new(Class::Context, true, 1), form, |writer| {
                    writer.integer_i128(integer, 1)?;
                    writer.constructed(Tag::new(Class::Context, true, 1), form, |writer| {
                        writer.constructed(Tag::new(Class::Context, true, 0), form, |writer| {
                            for index in 0..2500 {
                                let name = format!("GGIO1$MX$Block{index:04}$s1$q");
                                writer.primitive(
                                    Tag::new(Class::Universal, false, 26),
                                    name.as_bytes(),
                                )?;
                            }
                            Ok(())
                        })
                    })
                })
            })
        })
    })?;
    writer.finish()
}

fn link_budget() -> Result<DecodeBudget, ProtocolError> {
    let bound = 65000 + 4096;
    DecodeBudget::new(BudgetLimits {
        ber: Limits {
            max_depth: 64,
            max_input_bytes: bound * 3,
            max_work: bound * 8,
            ..Default::default()
        },
        max_work: bound * 8,
        ..Default::default()
    })
}

#[test]
fn large_directory_is_validated_within_one_presentation_budget() -> Result<(), Box<dyn StdError>> {
    for form in [LengthForm::Definite, LengthForm::Indefinite] {
        let mut owner = make_owner(1)?;
        let ticket = owner.admit(
            &Request::GetNameList {
                class: ObjectClass::NamedVariable,
                scope: ObjectScope::Domain(Cow::Borrowed("BenchLD0")),
                continue_after: None,
            },
            100,
            0,
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        assert_eq!(ticket.invoke_id, 1);
        let sent = owner.begin_send(ticket, 1)?.bytes.len();
        owner.written(ticket, 2)?;
        let payload = directory_payload(3, form)?;
        assert!(payload.len() < 65000);
        let mut decoded = link_budget()?;
        let mut session = established_contexts()?;
        let frame = session.receive_single(&payload, 3, 2, &mut decoded)?;
        let encoded = frame.as_ref().len();
        assert!(encoded > 62000 && encoded < payload.len());
        let received = owner.receive(17, frame, 3)?;
        let used = decoded.ber_usage();
        eprintln!(
            "DIRECTORY octets={} nested={encoded} request={sent} owner={used:?}",
            payload.len()
        );
        assert_eq!(used.input_bytes, payload.len() + sent);
        assert!(used.work < 552768);
        let ReceiveOutcome::Matched {
            ticket: actual,
            pdu:
                Pdu::Response {
                    service: Response::GetNameList { names, .. },
                    ..
                },
        } = received
        else {
            return Err(format!("rejected directory: {received:?}").into());
        };
        assert_eq!(ticket, actual);
        assert_eq!(names.len(), 2500);
        assert_eq!(
            names.first().map(AsRef::as_ref),
            Some("GGIO1$MX$Block0000$s1$q")
        );
        assert_eq!(
            names.last().map(AsRef::as_ref),
            Some("GGIO1$MX$Block2499$s1$q")
        );
        assert_eq!(owner.outstanding_count(), 0);
    }
    Ok(())
}

fn names() -> Request<'static> {
    Request::GetNameList {
        class: ObjectClass::Domain,
        scope: ObjectScope::Vmd,
        continue_after: None,
    }
}

#[test]
fn independent_value_vectors_keep_bits_types_and_full_width_integers() -> Result<(), ProtocolError>
{
    for line in include_str!("fixtures/mms_data_vectors.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        let (name, value) = line.split_once('=').expect("fixture row");
        let bytes = hex(value);
        if name == "access_denied" {
            assert!(matches!(
                data::decode_access_result(parse(&bytes)?, DataLimits::default(), &mut budget()?)?,
                AccessResult::Failure(AccessError::AccessDenied)
            ));
            continue;
        }
        let value = data::decode(&bytes, DataLimits::default(), &mut budget()?)?;
        let encoded = data::encode(
            &value,
            DataLimits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        let again = data::decode(&encoded, DataLimits::default(), &mut budget()?)?;
        assert_eq!(value, again, "{name}");
        if name == "float_negative_zero" {
            assert_eq!(value, Data::Float(FloatingPoint::Binary32(0x80000000)));
        }
        if name == "utc" {
            assert!(matches!(
                value,
                Data::UtcTime([0x65, 0, 0, 1, 0xff, 0xff, 0xfe, 0xa7])
            ));
        }
    }
    let wide = include_str!("fixtures/mms_wide_integer_vectors.txt");
    for (name, value) in [
        ("int128_min", Data::Integer(i128::MIN)),
        ("int128_max", Data::Integer(i128::MAX)),
        ("uint128_max", Data::Unsigned(u128::MAX)),
    ] {
        let bytes = vector(wide, name);
        assert_eq!(
            data::decode(&bytes, DataLimits::default(), &mut budget()?)?,
            value
        );
        assert_eq!(
            data::encode(
                &value,
                DataLimits::default(),
                EncodeLimits::default(),
                &mut budget()?
            )?
            .as_ref(),
            bytes
        );
    }
    Ok(())
}
#[test]
fn floating_point_nan_payloads_and_unknown_formats_are_not_coerced() -> Result<(), ProtocolError> {
    for bits in [
        0, 0x80000000, 0x7f800000, 0xff800000, 0x7fc01234, 0x7f800001,
    ] {
        let value = Data::Float(FloatingPoint::Binary32(bits));
        let bytes = data::encode(
            &value,
            DataLimits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        assert_eq!(
            data::decode(&bytes, DataLimits::default(), &mut budget()?)?,
            value
        );
    }
    assert!(matches!(
        data::decode(&[0x87, 0], DataLimits::default(), &mut budget()?),
        Err(ProtocolError::InvalidMms(
            "FloatingPoint lacks exponent-width octet"
        ))
    ));
    assert!(matches!(
        data::decode(
            &[0x87, 3, 5, 0x3c, 0],
            DataLimits::default(),
            &mut budget()?
        ),
        Err(ProtocolError::UnsupportedMms {
            kind: "FloatingPoint representation",
            tag: 7
        })
    ));
    assert!(matches!(
        data::decode(&[0x88, 0], DataLimits::default(), &mut budget()?),
        Err(ProtocolError::UnsupportedMms {
            kind: "Data",
            tag: 8
        })
    ));
    assert!(matches!(
        data::decode(&[0x90, 1, 0xff], DataLimits::default(), &mut budget()?),
        Err(ProtocolError::InvalidMms("MMSString is not valid UTF-8"))
    ));
    Ok(())
}
#[test]
fn native_tcp_capture_decodes_and_requests_encode_identically() -> Result<(), ProtocolError> {
    for (name, _) in [
        ("get_names_request", 1),
        ("get_attributes_request", 2),
        ("read_request", 3),
        ("read_missing_request", 4),
    ] {
        let bytes = peer(name);
        let Pdu::Request { invoke_id, service } =
            codec::decode(&bytes, CodecLimits::default(), &mut budget()?)?
        else {
            panic!("request");
        };
        assert_eq!(
            codec::encode_request(
                invoke_id,
                &service,
                CodecLimits::default(),
                EncodeLimits::default(),
                &mut budget()?
            )?
            .as_ref(),
            bytes
        );
    }
    let names = peer("get_names_response");
    let Pdu::Response {
        service: Response::GetNameList {
            names,
            more_follows,
        },
        ..
    } = codec::decode(&names, CodecLimits::default(), &mut budget()?)?
    else {
        panic!("names response");
    };
    assert_eq!(names, ["SampleIEDDevice1"]);
    assert!(!more_follows);
    let attributes = peer("get_attributes_response");
    let Pdu::Response {
        service:
            Response::GetVariableAccessAttributes {
                deletable,
                specification: TypeSpecification::Structure { components, .. },
            },
        ..
    } = codec::decode(&attributes, CodecLimits::default(), &mut budget()?)?
    else {
        panic!("attribute response");
    };
    assert!(!deletable);
    assert_eq!(components.len(), 2);
    assert_eq!(components[0].name.as_deref(), Some("q"));
    assert_eq!(
        components[0].specification,
        TypeSpecification::BitString(-13)
    );
    assert_eq!(components[1].specification, TypeSpecification::UtcTime);
    let missing = peer("read_missing_response");
    assert!(
        matches!(codec::decode(&missing,CodecLimits::default(),&mut budget()?)?,Pdu::Response{service:Response::Read{results,..},..}if matches!(results.as_slice(),[AccessResult::Failure(AccessError::ObjectNonExistent)]))
    );
    Ok(())
}
#[test]
fn native_initiate_round_trip_and_negotiation_reject_amplified_limits() -> Result<(), ProtocolError>
{
    let proposed_bytes = peer("initiate_request");
    let response_bytes = peer("initiate_response");
    let proposal = initiate::decode(&proposed_bytes, InitiateLimits::default(), &mut budget()?)?;
    let mut response =
        initiate::decode(&response_bytes, InitiateLimits::default(), &mut budget()?)?;
    assert_eq!(
        initiate::encode(
            &proposal,
            InitiateLimits::default(),
            EncodeLimits::default(),
            &mut budget()?
        )?
        .as_ref(),
        proposed_bytes
    );
    assert_eq!(
        initiate::encode(
            &response,
            InitiateLimits::default(),
            EncodeLimits::default(),
            &mut budget()?
        )?
        .as_ref(),
        response_bytes
    );
    let negotiated = Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?;
    assert_eq!(negotiated.send_pdu_bytes(), 65000);
    assert!(negotiated.supports(Service::Read));
    response.max_outstanding_calling = 6;
    assert!(matches!(
        Negotiated::from_response(&proposal, &response, NegotiationLimits::default()),
        Err(ProtocolError::InvalidMms(_))
    ));
    response.max_outstanding_calling = 5;
    response.local_detail = None;
    assert!(matches!(
        Negotiated::from_response(&proposal, &response, NegotiationLimits::default()),
        Err(ProtocolError::InvalidMms(
            "peer/local PDU size requires explicit engineering policy when omitted"
        ))
    ));
    Ok(())
}
#[test]
fn queued_deadline_and_cancel_retire_without_any_writer_lease() -> Result<(), OwnerError> {
    let mut owner = make_owner(1)?;
    let baseline = owner.retained_bytes();
    let first = owner.admit(&read(), 10, 0, EncodeLimits::default(), &mut budget()?)?;
    assert!(matches!(
        owner.begin_send(first, 10),
        Err(OwnerError::DeadlineElapsed)
    ));
    let expired = owner.expire(10)?;
    assert_eq!(
        expired.retired,
        [Retirement::NotSent {
            ticket: first,
            reason: RetirementReason::Deadline
        }]
    );
    assert!(!expired.close_required);
    assert_eq!(owner.retained_bytes(), baseline);
    let second = owner.admit(&read(), 30, 11, EncodeLimits::default(), &mut budget()?)?;
    assert_ne!(first.invoke_id, second.invoke_id);
    let cancelled = owner.cancel(second, 12)?;
    assert_eq!(
        cancelled.retired,
        [Retirement::NotSent {
            ticket: second,
            reason: RetirementReason::Cancelled
        }]
    );
    assert_eq!(owner.outstanding_count(), 0);
    assert_eq!(owner.retained_bytes(), baseline);
    Ok(())
}
#[test]
fn response_timeout_holds_remote_window_until_its_own_late_reply() -> Result<(), OwnerError> {
    let mut owner = make_owner(1)?;
    let first = owner.admit(&read(), 10, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(first, 1)?;
    assert_eq!(owner.written(first, 2)?, WriteCompletion::AwaitingResponse);
    let second = owner.admit(&read(), 100, 2, EncodeLimits::default(), &mut budget()?)?;
    let expired = owner.expire(10)?;
    assert_eq!(
        expired.retired,
        [Retirement::Unconfirmed {
            ticket: first,
            reason: RetirementReason::Deadline
        }]
    );
    assert!(!expired.close_required);
    assert_eq!(owner.outstanding_count(), 1);
    assert!(matches!(
        owner.begin_send(second, 11),
        Err(OwnerError::WindowFull)
    ));
    let late = response_with_id("read_response", first.invoke_id)?;
    assert!(
        matches!(owner.receive(17,budget()?.standalone(&late),12)?,ReceiveOutcome::Late{invoke_id,..}if invoke_id==first.invoke_id)
    );
    assert_eq!(owner.outstanding_count(), 0);
    owner.begin_send(second, 13)?;
    owner.written(second, 14)?;
    assert!(matches!(
        owner.receive(17, budget()?.standalone(&late), 15)?,
        ReceiveOutcome::Late { .. }
    ));
    assert_eq!(owner.pending_count(), 1);
    let current = response_with_id("read_response", second.invoke_id)?;
    assert!(
        matches!(owner.receive(17,budget()?.standalone(&current),16)?,ReceiveOutcome::Matched{ticket,..}if ticket==second)
    );
    assert_eq!(owner.pending_count(), 0);
    Ok(())
}
#[test]
fn writer_expiry_or_cancel_requires_joined_transport_teardown() -> Result<(), OwnerError> {
    for cancel in [false, true] {
        let mut owner = make_owner(1)?;
        let ticket = owner.admit(&read(), 10, 0, EncodeLimits::default(), &mut budget()?)?;
        let lease = owner.begin_send(ticket, 1)?;
        assert_eq!(lease.deadline_ms, 10);
        let result = if cancel {
            owner.cancel(ticket, 2)?
        } else {
            owner.expire(10)?
        };
        assert!(result.close_required);
        assert!(
            matches!(result.retired.as_slice(),[Retirement::Unconfirmed{ticket:actual,..}]if *actual==ticket)
        );
        assert_eq!(owner.state(), State::Closing);
        assert!(matches!(
            owner.admit(&names(), 100, 11, EncodeLimits::default(), &mut budget()?),
            Err(OwnerError::NotOpen)
        ));
        drop(lease);
        owner.transport_closed()?;
        assert_eq!(owner.state(), State::Closed);
        assert_eq!(owner.pending_count(), 0);
    }
    Ok(())
}
#[test]
fn orphan_grace_is_bounded_and_does_not_release_remote_slots_early() -> Result<(), OwnerError> {
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&read(), 10, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    owner.written(ticket, 2)?;
    owner.expire(10)?;
    assert_eq!(owner.next_deadline_ms(), Some(30));
    assert!(!owner.expire(29)?.close_required);
    assert!(owner.expire(30)?.close_required);
    assert_eq!(owner.outstanding_count(), 1);
    owner.transport_closed()?;
    assert_eq!(owner.outstanding_count(), 0);
    Ok(())
}
#[test]
fn stale_association_wrong_service_and_wrong_result_count_cannot_complete_requests(
) -> Result<(), OwnerError> {
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    owner.written(ticket, 2)?;
    let data = response_with_id("read_response", ticket.invoke_id)?;
    assert!(matches!(
        owner.receive(16, budget()?.standalone(&data), 0)?,
        ReceiveOutcome::StaleAssociation
    ));
    assert_eq!(owner.outstanding_count(), 1);
    let wrong = response_with_id("get_names_response", ticket.invoke_id)?;
    assert!(matches!(
        owner.receive(17, budget()?.standalone(&wrong), 3)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms("response service differs from the issued request")
        }
    ));
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    owner.written(ticket, 2)?;
    let empty = [0xa1, 7, 2, 1, 1, 0xa4, 2, 0xa1, 0];
    assert!(matches!(
        owner.receive(17, budget()?.standalone(&empty), 3)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms(
                "Read access-result count differs from requested variable count"
            )
        }
    ));
    Ok(())
}
#[test]
fn response_first_observed_after_deadline_is_retired_not_delivered() -> Result<(), OwnerError> {
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&read(), 10, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    owner.written(ticket, 2)?;
    let bytes = response_with_id("read_response", ticket.invoke_id)?;
    assert!(matches!(
        owner.receive(17, budget()?.standalone(&bytes), 10)?,
        ReceiveOutcome::Late {
            newly_retired: Some(Retirement::Unconfirmed {
                reason: RetirementReason::Deadline,
                ..
            }),
            ..
        }
    ));
    assert_eq!(owner.pending_count(), 0);
    assert!(matches!(
        owner.written(ticket, 11)?,
        WriteCompletion::IgnoredRetired
    ));
    Ok(())
}
#[test]
fn empty_more_follows_page_and_requested_specification_omission_are_explicit_errors(
) -> Result<(), OwnerError> {
    let mut ledger = make_owner(1)?;
    let ticket = ledger.admit(&names(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    // moreFollows defaults TRUE when omitted; empty identifiers cannot make progress.
    let empty = [0xa1, 7, 2, 1, 1, 0xa1, 2, 0xa0, 0];
    assert!(matches!(
        ledger.receive(17, budget()?.standalone(&empty), 3)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms("GetNameList continuation made no progress")
        }
    ));
    let mut ledger = make_owner(1)?;
    let mut request = read();
    let Request::Read {
        specification_with_result,
        ..
    } = &mut request
    else {
        panic!("Read");
    };
    *specification_with_result = true;
    let ticket = ledger.admit(&request, 100, 0, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    let bytes = response_with_id("read_response", ticket.invoke_id)?;
    assert!(matches!(
        ledger.receive(17, budget()?.standalone(&bytes), 3)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms(
                "Read response omitted requested variable specification"
            )
        }
    ));
    Ok(())
}
#[test]
fn codec_budgets_apply_to_recursive_values_and_all_truncated_peer_prefixes(
) -> Result<(), ProtocolError> {
    let array = [0xa1, 5, 0xa1, 3, 0x83, 1, 1];
    assert!(matches!(
        data::decode(
            &array,
            DataLimits {
                max_depth: 2,
                ..Default::default()
            },
            &mut budget()?
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "MMS Data depth",
            limit: 2
        })
    ));
    let raw = peer("read_response");
    for size in 0..raw.len() {
        assert!(matches!(
            codec::decode(&raw[..size], CodecLimits::default(), &mut budget()?),
            Err(ProtocolError::Truncated { .. })
        ));
    }
    let raw = peer("get_attributes_response");
    let mut b = DecodeBudget::new(BudgetLimits {
        max_items: 1,
        ..Default::default()
    })?;
    assert!(matches!(
        codec::decode(&raw, CodecLimits::default(), &mut b),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 schema items",
            limit: 1
        })
    ));
    Ok(())
}

#[test]
fn active_writer_is_exclusive_and_keeps_its_byte_charge_when_reply_arrives_first(
) -> Result<(), OwnerError> {
    let mut ledger = make_owner(2)?;
    let first = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    let lease = ledger.begin_send(first, 1)?;
    let second = ledger.admit(&read(), 100, 1, EncodeLimits::default(), &mut budget()?)?;
    assert!(matches!(
        ledger.begin_send(second, 1),
        Err(OwnerError::WriterBusy)
    ));
    let before = ledger.retained_bytes();
    let bytes = response_with_id("read_response", first.invoke_id)?;
    assert!(
        matches!(ledger.receive(17,budget()?.standalone(&bytes),2)?,ReceiveOutcome::Matched{ticket,..}if ticket==first)
    );
    assert_eq!(ledger.retained_bytes(), before);
    assert_eq!(ledger.outstanding_count(), 0);
    assert!(matches!(
        ledger.begin_send(second, 2),
        Err(OwnerError::WriterBusy)
    ));
    assert_eq!(ledger.written(first, 3)?, WriteCompletion::IgnoredRetired);
    assert_eq!(ledger.retained_bytes(), before - lease.bytes.len());
    drop(lease);
    ledger.begin_send(second, 4)?;
    Ok(())
}
#[test]
fn negotiated_window_correlates_out_of_order_services_without_reusing_ids() -> Result<(), OwnerError>
{
    let mut ledger = make_owner(2)?;
    let first = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(first, 1)?;
    assert_eq!(ledger.written(first, 2)?, WriteCompletion::AwaitingResponse);
    let second = ledger.admit(&names(), 100, 2, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(second, 3)?;
    assert_eq!(
        ledger.written(second, 4)?,
        WriteCompletion::AwaitingResponse
    );
    let third = ledger.admit(&read(), 100, 4, EncodeLimits::default(), &mut budget()?)?;
    assert_eq!(ledger.outstanding_count(), 2);
    assert!(matches!(
        ledger.begin_send(third, 5),
        Err(OwnerError::WindowFull)
    ));

    let second_response = response_with_id("get_names_response", second.invoke_id)?;
    assert!(matches!(
        ledger.receive(17,budget()?.standalone(&second_response),6)?,
        ReceiveOutcome::Matched { ticket, .. } if ticket == second
    ));
    ledger.begin_send(third, 7)?;
    assert_eq!(ledger.written(third, 8)?, WriteCompletion::AwaitingResponse);
    assert_eq!(ledger.outstanding_count(), 2);
    let first_response = response_with_id("read_response", first.invoke_id)?;
    assert!(matches!(
        ledger.receive(17,budget()?.standalone(&first_response),9)?,
        ReceiveOutcome::Matched { ticket, .. } if ticket == first
    ));
    let third_response = response_with_id("read_response", third.invoke_id)?;
    assert!(matches!(
        ledger.receive(17,budget()?.standalone(&third_response),10)?,
        ReceiveOutcome::Matched { ticket, .. } if ticket == third
    ));
    assert_eq!(ledger.outstanding_count(), 0);
    assert_eq!(ledger.pending_count(), 0);
    assert!(first.invoke_id < second.invoke_id && second.invoke_id < third.invoke_id);
    Ok(())
}
#[test]
fn stale_tickets_cannot_advance_current_time_and_grace_overflow_never_closes_early(
) -> Result<(), OwnerError> {
    let mut ledger = make_owner(1)?;
    let ticket = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    let stale = Ticket {
        association: 16,
        ..ticket
    };
    assert!(matches!(
        ledger.cancel(stale, u64::MAX),
        Err(OwnerError::StaleAssociation)
    ));
    assert!(matches!(
        ledger.begin_send(stale, u64::MAX),
        Err(OwnerError::StaleAssociation)
    ));
    assert!(matches!(
        ledger.written(stale, u64::MAX),
        Err(OwnerError::StaleAssociation)
    ));
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    let mut ledger = RequestOwner::new(
        17,
        OwnerLimits {
            retired_response_grace_ms: 20,
            ..Default::default()
        },
        negotiated(1)?,
        CodecLimits::default(),
        u64::MAX - 100,
    )?;
    let ticket = ledger.admit(
        &read(),
        u64::MAX - 2,
        u64::MAX - 100,
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    ledger.begin_send(ticket, u64::MAX - 90)?;
    ledger.written(ticket, u64::MAX - 80)?;
    assert!(!ledger.expire(u64::MAX - 3)?.close_required);
    assert_eq!(ledger.state(), State::Open);
    let expired = ledger.expire(u64::MAX - 2)?;
    assert!(expired.close_required);
    assert_eq!(
        expired.retired,
        [Retirement::Unconfirmed {
            ticket,
            reason: RetirementReason::Deadline
        }]
    );
    Ok(())
}
#[test]
fn byte_admission_and_negotiated_receive_size_fail_before_claiming_or_parsing(
) -> Result<(), OwnerError> {
    let base = RequestOwner::new(
        17,
        OwnerLimits {
            max_pending: 1,
            ..Default::default()
        },
        negotiated(1)?,
        CodecLimits::default(),
        0,
    )?
    .retained_bytes();
    let bytes = codec::encode_request(
        1,
        &read(),
        CodecLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let mut ledger = RequestOwner::new(
        17,
        OwnerLimits {
            max_pending: 1,
            max_retained_bytes: base + bytes.len() - 1,
            ..Default::default()
        },
        negotiated(1)?,
        CodecLimits::default(),
        0,
    )?;
    assert!(matches!(
        ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?),
        Err(OwnerError::BytesFull)
    ));
    assert_eq!(ledger.pending_count(), 0);
    assert_eq!(ledger.retained_bytes(), base);
    let ticket = ledger.admit(&names(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    assert_eq!(ticket.invoke_id, 1);
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    let malicious = vec![0; 65001];
    let mut decode_budget = budget()?;
    assert!(matches!(
        ledger.receive(17, decode_budget.standalone(&malicious), 3)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::LimitExceeded {
                resource: "negotiated MMS receive PDU",
                limit: 65000
            }
        }
    ));
    assert_eq!(decode_budget.ber_usage().input_bytes, 0);
    Ok(())
}
#[test]
fn calling_capabilities_advertise_exact_read_and_report_profiles() -> Result<(), ProtocolError> {
    let poll = CallingCapabilities::default()
        .parameter(ParameterCbb::Str1)
        .parameter(ParameterCbb::Str2)
        .parameter(ParameterCbb::Vnam)
        .parameter(ParameterCbb::Valt)
        .service(Service::GetNameList)
        .service(Service::Read)
        .service(Service::GetVariableAccessAttributes);
    assert_eq!(poll.parameter_bytes(), [0xf0, 0]);
    assert_eq!(poll.service_bytes(), [0x4a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let reporting = poll
        .parameter(ParameterCbb::Vlis)
        .service(Service::Write)
        .service(Service::GetNamedVariableListAttributes)
        .information_reports();
    assert_eq!(reporting.parameter_bytes(), [0xf1, 0]);
    assert_eq!(
        reporting.service_bytes(),
        [0x4e, 0x08, 0, 0, 0, 0, 0, 0, 0, 0x01, 0]
    );
    let request = peer("initiate_request");
    let independent = initiate::decode(&request, InitiateLimits::default(), &mut budget()?)?;
    assert_eq!(independent.parameter_support.as_bits()?.bytes()[0], 0xf1);
    let supported = independent.services_supported.as_bits()?;
    for (index, bit) in reporting.service_bytes().iter().enumerate() {
        assert_eq!(supported.bytes()[index] & bit, *bit);
    }
    Ok(())
}

#[test]
fn peer_service_advertisement_is_not_rewritten_as_parameter_intersection(
) -> Result<(), ProtocolError> {
    let p = peer("initiate_request");
    let r = peer("initiate_response");
    let mut proposal = initiate::decode(&p, InitiateLimits::default(), &mut budget()?)?;
    let response = initiate::decode(&r, InitiateLimits::default(), &mut budget()?)?;
    proposal.services_supported = BitString::new(0, &[0; 11])?.into();
    assert!(
        Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?
            .supports(Service::Read)
    );
    assert!(
        Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?
            .supports_information_reports()
    );
    proposal.parameter_support = BitString::new(5, &[0, 0])?.into();
    assert!(matches!(
        Negotiated::from_response(&proposal, &response, NegotiationLimits::default()),
        Err(ProtocolError::InvalidMms(
            "peer selected an unproposed parameter capability"
        ))
    ));
    let malformed = vector(
        include_str!("fixtures/mms_wide_integer_vectors.txt"),
        "pyasn1_061_invalid_int128_min",
    );
    assert!(matches!(
        data::decode(&malformed, DataLimits::default(), &mut budget()?),
        Err(ProtocolError::InvalidValue(
            "INTEGER has redundant sign octets"
        ))
    ));
    Ok(())
}

#[test]
fn whole_service_error_is_correlated_without_becoming_a_success_value() -> Result<(), OwnerError> {
    let mut ledger = make_owner(1)?;
    let ticket = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    let failure = hex("a20a800101a205a003870103");
    assert!(
        matches!(ledger.receive(17,budget()?.standalone(&failure),3)?,ReceiveOutcome::Matched{ticket:actual,pdu:Pdu::ConfirmedError{error:ServiceError{class:7,code:3,..},..}}if actual==ticket)
    );
    assert_eq!(ledger.pending_count(), 0);
    assert_eq!(ledger.state(), State::Open);
    let ticket = ledger.admit(&read(), 100, 4, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 5)?;
    ledger.written(ticket, 6)?;
    assert!(matches!(
        ledger.receive(17, budget()?.standalone(&hex("a403850100")), 7)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms("uncorrelated MMS Reject")
        }
    ));
    Ok(())
}
#[test]
fn echoed_read_specification_must_match_the_exact_original_object_names() -> Result<(), OwnerError>
{
    let wrong_request = Request::Read {
        specification_with_result: false,
        access: VariableAccess::Explicit(
            vec![ObjectName::Domain {
                domain: Cow::Borrowed("different-domain"),
                item: Cow::Borrowed("LLN0$ST$Mod"),
            }]
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
    };
    let raw = codec::encode_request(
        1,
        &wrong_request,
        CodecLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let root = parse(&raw)?;
    let Value::Constructed(outer) = root.value else {
        panic!("PDU");
    };
    let Value::Constructed(read_fields) = &outer[1].value else {
        panic!("Read");
    };
    let Value::Constructed(access) = &read_fields[0].value else {
        panic!("access wrapper");
    };
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.constructed(
        Tag::new(Class::Context, true, 1),
        LengthForm::Definite,
        |w| {
            w.unsigned_u64(Tag::new(Class::Universal, false, 2), 1)?;
            w.constructed(
                Tag::new(Class::Context, true, 4),
                LengthForm::Definite,
                |w| {
                    w.constructed(
                        Tag::new(Class::Context, true, 0),
                        LengthForm::Definite,
                        |w| w.element(&access[0]),
                    )?;
                    w.constructed(
                        Tag::new(Class::Context, true, 1),
                        LengthForm::Definite,
                        |w| w.boolean(Tag::new(Class::Context, false, 3), true),
                    )
                },
            )
        },
    )?;
    let response = writer.finish()?;
    let mut ledger = make_owner(1)?;
    let ticket = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    assert!(matches!(
        ledger.receive(17, budget()?.standalone(&response), 3)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms(
                "Read variable specification differs from the request"
            )
        }
    ));
    Ok(())
}
