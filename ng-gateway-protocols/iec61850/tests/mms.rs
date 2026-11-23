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
};
use std::borrow::Cow;

const CAPTURE: &str = include_str!("fixtures/mms_peer_vectors.txt");
const R1_CAPTURE: &str = include_str!("fixtures/mms_peer_r1_vectors.txt");
fn hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).expect("fixture ASCII"), 16)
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
    let mut b = ber::DecodeBudget::new(ber::Limits::default())?;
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
    let proposal = initiate::decode(&a, initiate::Limits::default(), &mut budget()?)?;
    let mut response = initiate::decode(&b, initiate::Limits::default(), &mut budget()?)?;
    response.max_outstanding_calling = window;
    Negotiated::from_response(&proposal, &response, NegotiationLimits::default())
}
fn make_owner(window: i16) -> Result<RequestOwner, owner::Error> {
    RequestOwner::new(
        17,
        owner::Limits {
            retired_response_grace_ms: 20,
            ..Default::default()
        },
        negotiated(window)?,
        codec::Limits::default(),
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
            codec::decode(&bytes, codec::Limits::default(), &mut budget()?)?
        else {
            panic!("fixture must be a confirmed request: {name}");
        };
        let encoded = codec::encode_request(
            invoke_id,
            &service,
            codec::Limits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        if name == "dataset_read_with_specification_request" {
            // X.690 BER allows any nonzero TRUE octet. The reference peer uses
            // 0x01, while this encoder emits 0xff; both identify the same request.
            assert_eq!(
                codec::decode(&encoded, codec::Limits::default(), &mut budget()?)?,
                Pdu::Request { invoke_id, service },
            );
        } else {
            assert_eq!(encoded.as_ref(), bytes, "{name}");
        }
    }
    assert!(matches!(
        codec::decode(
            &r1_peer("dataset_directory_response"),
            codec::Limits::default(),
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
            codec::Limits {
                max_variables: 1,
                max_named_list_members: 3,
                ..codec::Limits::default()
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
            codec::Limits {
                max_named_list_members: 2,
                ..codec::Limits::default()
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
            codec::Limits::default(),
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
            codec::Limits::default(),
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
            codec::Limits::default(),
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
            codec::Limits::default(),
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
            codec::Limits::default(),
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
            codec::decode(&r1_peer(name), codec::Limits::default(), &mut budget()?)?,
            Pdu::Unconfirmed(codec::InformationReport {
                access: VariableAccess::Named(ObjectName::Vmd(report_name)),
                results,
            }) if report_name == "RPT" && results.len() > 5
        ));
    }
    Ok(())
}

#[test]
fn unsolicited_information_report_does_not_consume_a_pending_write() -> Result<(), owner::Error> {
    let request_bytes = r1_peer("write_config_request");
    let Pdu::Request {
        service: request, ..
    } = codec::decode(&request_bytes, codec::Limits::default(), &mut budget()?)?
    else {
        panic!("captured Write request");
    };
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&request, 100, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    assert_eq!(owner.written(ticket, 2)?, WriteCompletion::AwaitingResponse);

    let report = r1_peer("information_report");
    let ReceiveOutcome::Unconfirmed(frame) = owner.receive(17, &report, 3, &mut budget()?)? else {
        return Err(owner::Error::Protocol(ProtocolError::InvalidMms(
            "captured report was not delivered as unconfirmed",
        )));
    };
    assert_eq!(frame.raw(), report.as_slice());
    assert!(matches!(
        frame.report(),
        codec::InformationReport {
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
        owner.receive(17, &response, 4, &mut budget()?)?,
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
                data::decode_access_result(
                    parse(&bytes)?,
                    data::Limits::default(),
                    &mut budget()?
                )?,
                AccessResult::Failure(AccessError::AccessDenied)
            ));
            continue;
        }
        let value = data::decode(&bytes, data::Limits::default(), &mut budget()?)?;
        let encoded = data::encode(
            &value,
            data::Limits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        let again = data::decode(&encoded, data::Limits::default(), &mut budget()?)?;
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
            data::decode(&bytes, data::Limits::default(), &mut budget()?)?,
            value
        );
        assert_eq!(
            data::encode(
                &value,
                data::Limits::default(),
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
            data::Limits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        assert_eq!(
            data::decode(&bytes, data::Limits::default(), &mut budget()?)?,
            value
        );
    }
    assert!(matches!(
        data::decode(&[0x87, 0], data::Limits::default(), &mut budget()?),
        Err(ProtocolError::InvalidMms(
            "FloatingPoint lacks exponent-width octet"
        ))
    ));
    assert!(matches!(
        data::decode(
            &[0x87, 3, 5, 0x3c, 0],
            data::Limits::default(),
            &mut budget()?
        ),
        Err(ProtocolError::UnsupportedMms {
            kind: "FloatingPoint representation",
            tag: 7
        })
    ));
    assert!(matches!(
        data::decode(&[0x88, 0], data::Limits::default(), &mut budget()?),
        Err(ProtocolError::UnsupportedMms {
            kind: "Data",
            tag: 8
        })
    ));
    assert!(matches!(
        data::decode(&[0x90, 1, 0xff], data::Limits::default(), &mut budget()?),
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
            codec::decode(&bytes, codec::Limits::default(), &mut budget()?)?
        else {
            panic!("request");
        };
        assert_eq!(
            codec::encode_request(
                invoke_id,
                &service,
                codec::Limits::default(),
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
    } = codec::decode(&names, codec::Limits::default(), &mut budget()?)?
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
    } = codec::decode(&attributes, codec::Limits::default(), &mut budget()?)?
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
        matches!(codec::decode(&missing,codec::Limits::default(),&mut budget()?)?,Pdu::Response{service:Response::Read{results,..},..}if matches!(results.as_slice(),[AccessResult::Failure(AccessError::ObjectNonExistent)]))
    );
    Ok(())
}
#[test]
fn native_initiate_round_trip_and_negotiation_reject_amplified_limits() -> Result<(), ProtocolError>
{
    let proposed_bytes = peer("initiate_request");
    let response_bytes = peer("initiate_response");
    let proposal = initiate::decode(&proposed_bytes, initiate::Limits::default(), &mut budget()?)?;
    let mut response =
        initiate::decode(&response_bytes, initiate::Limits::default(), &mut budget()?)?;
    assert_eq!(
        initiate::encode(
            &proposal,
            initiate::Limits::default(),
            EncodeLimits::default(),
            &mut budget()?
        )?
        .as_ref(),
        proposed_bytes
    );
    assert_eq!(
        initiate::encode(
            &response,
            initiate::Limits::default(),
            EncodeLimits::default(),
            &mut budget()?
        )?
        .as_ref(),
        response_bytes
    );
    let negotiated = Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?;
    assert_eq!(negotiated.send_pdu_bytes(), 65000);
    assert!(negotiated.supports(initiate::Service::Read));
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
fn queued_deadline_and_cancel_retire_without_any_writer_lease() -> Result<(), owner::Error> {
    let mut owner = make_owner(1)?;
    let baseline = owner.retained_bytes();
    let first = owner.admit(&read(), 10, 0, EncodeLimits::default(), &mut budget()?)?;
    assert!(matches!(
        owner.begin_send(first, 10),
        Err(owner::Error::DeadlineElapsed)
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
fn response_timeout_holds_remote_window_until_its_own_late_reply() -> Result<(), owner::Error> {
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
        Err(owner::Error::WindowFull)
    ));
    let late = response_with_id("read_response", first.invoke_id)?;
    assert!(
        matches!(owner.receive(17,&late,12,&mut budget()?)?,ReceiveOutcome::Late{invoke_id,..}if invoke_id==first.invoke_id)
    );
    assert_eq!(owner.outstanding_count(), 0);
    owner.begin_send(second, 13)?;
    owner.written(second, 14)?;
    assert!(matches!(
        owner.receive(17, &late, 15, &mut budget()?)?,
        ReceiveOutcome::Late { .. }
    ));
    assert_eq!(owner.pending_count(), 1);
    let current = response_with_id("read_response", second.invoke_id)?;
    assert!(
        matches!(owner.receive(17,&current,16,&mut budget()?)?,ReceiveOutcome::Matched{ticket,..}if ticket==second)
    );
    assert_eq!(owner.pending_count(), 0);
    Ok(())
}
#[test]
fn writer_expiry_or_cancel_requires_joined_transport_teardown() -> Result<(), owner::Error> {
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
        assert_eq!(owner.state(), owner::State::Closing);
        assert!(matches!(
            owner.admit(&names(), 100, 11, EncodeLimits::default(), &mut budget()?),
            Err(owner::Error::NotOpen)
        ));
        drop(lease);
        owner.transport_closed()?;
        assert_eq!(owner.state(), owner::State::Closed);
        assert_eq!(owner.pending_count(), 0);
    }
    Ok(())
}
#[test]
fn orphan_grace_is_bounded_and_does_not_release_remote_slots_early() -> Result<(), owner::Error> {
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
) -> Result<(), owner::Error> {
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    owner.written(ticket, 2)?;
    let data = response_with_id("read_response", ticket.invoke_id)?;
    assert!(matches!(
        owner.receive(16, &data, 0, &mut budget()?)?,
        ReceiveOutcome::StaleAssociation
    ));
    assert_eq!(owner.outstanding_count(), 1);
    let wrong = response_with_id("get_names_response", ticket.invoke_id)?;
    assert!(matches!(
        owner.receive(17, &wrong, 3, &mut budget()?)?,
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
        owner.receive(17, &empty, 3, &mut budget()?)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms(
                "Read access-result count differs from requested variable count"
            )
        }
    ));
    Ok(())
}
#[test]
fn response_first_observed_after_deadline_is_retired_not_delivered() -> Result<(), owner::Error> {
    let mut owner = make_owner(1)?;
    let ticket = owner.admit(&read(), 10, 0, EncodeLimits::default(), &mut budget()?)?;
    owner.begin_send(ticket, 1)?;
    owner.written(ticket, 2)?;
    let bytes = response_with_id("read_response", ticket.invoke_id)?;
    assert!(matches!(
        owner.receive(17, &bytes, 10, &mut budget()?)?,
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
) -> Result<(), owner::Error> {
    let mut ledger = make_owner(1)?;
    let ticket = ledger.admit(&names(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    // moreFollows defaults TRUE when omitted; empty identifiers cannot make progress.
    let empty = [0xa1, 7, 2, 1, 1, 0xa1, 2, 0xa0, 0];
    assert!(matches!(
        ledger.receive(17, &empty, 3, &mut budget()?)?,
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
        ledger.receive(17, &bytes, 3, &mut budget()?)?,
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
            data::Limits {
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
            codec::decode(&raw[..size], codec::Limits::default(), &mut budget()?),
            Err(ProtocolError::Truncated { .. })
        ));
    }
    let raw = peer("get_attributes_response");
    let mut b = DecodeBudget::new(BudgetLimits {
        max_items: 1,
        ..Default::default()
    })?;
    assert!(matches!(
        codec::decode(&raw, codec::Limits::default(), &mut b),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 schema items",
            limit: 1
        })
    ));
    Ok(())
}

#[test]
fn active_writer_is_exclusive_and_keeps_its_byte_charge_when_reply_arrives_first(
) -> Result<(), owner::Error> {
    let mut ledger = make_owner(2)?;
    let first = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    let lease = ledger.begin_send(first, 1)?;
    let second = ledger.admit(&read(), 100, 1, EncodeLimits::default(), &mut budget()?)?;
    assert!(matches!(
        ledger.begin_send(second, 1),
        Err(owner::Error::WriterBusy)
    ));
    let before = ledger.retained_bytes();
    let bytes = response_with_id("read_response", first.invoke_id)?;
    assert!(
        matches!(ledger.receive(17,&bytes,2,&mut budget()?)?,ReceiveOutcome::Matched{ticket,..}if ticket==first)
    );
    assert_eq!(ledger.retained_bytes(), before);
    assert_eq!(ledger.outstanding_count(), 0);
    assert!(matches!(
        ledger.begin_send(second, 2),
        Err(owner::Error::WriterBusy)
    ));
    assert_eq!(ledger.written(first, 3)?, WriteCompletion::IgnoredRetired);
    assert_eq!(ledger.retained_bytes(), before - lease.bytes.len());
    drop(lease);
    ledger.begin_send(second, 4)?;
    Ok(())
}
#[test]
fn negotiated_window_correlates_out_of_order_services_without_reusing_ids(
) -> Result<(), owner::Error> {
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
        Err(owner::Error::WindowFull)
    ));

    let second_response = response_with_id("get_names_response", second.invoke_id)?;
    assert!(matches!(
        ledger.receive(17, &second_response, 6, &mut budget()?)?,
        ReceiveOutcome::Matched { ticket, .. } if ticket == second
    ));
    ledger.begin_send(third, 7)?;
    assert_eq!(ledger.written(third, 8)?, WriteCompletion::AwaitingResponse);
    assert_eq!(ledger.outstanding_count(), 2);
    let first_response = response_with_id("read_response", first.invoke_id)?;
    assert!(matches!(
        ledger.receive(17, &first_response, 9, &mut budget()?)?,
        ReceiveOutcome::Matched { ticket, .. } if ticket == first
    ));
    let third_response = response_with_id("read_response", third.invoke_id)?;
    assert!(matches!(
        ledger.receive(17, &third_response, 10, &mut budget()?)?,
        ReceiveOutcome::Matched { ticket, .. } if ticket == third
    ));
    assert_eq!(ledger.outstanding_count(), 0);
    assert_eq!(ledger.pending_count(), 0);
    assert!(first.invoke_id < second.invoke_id && second.invoke_id < third.invoke_id);
    Ok(())
}
#[test]
fn stale_tickets_cannot_advance_current_time_and_grace_overflow_never_closes_early(
) -> Result<(), owner::Error> {
    let mut ledger = make_owner(1)?;
    let ticket = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    let stale = owner::Ticket {
        association: 16,
        ..ticket
    };
    assert!(matches!(
        ledger.cancel(stale, u64::MAX),
        Err(owner::Error::StaleAssociation)
    ));
    assert!(matches!(
        ledger.begin_send(stale, u64::MAX),
        Err(owner::Error::StaleAssociation)
    ));
    assert!(matches!(
        ledger.written(stale, u64::MAX),
        Err(owner::Error::StaleAssociation)
    ));
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    let mut ledger = RequestOwner::new(
        17,
        owner::Limits {
            retired_response_grace_ms: 20,
            ..Default::default()
        },
        negotiated(1)?,
        codec::Limits::default(),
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
    assert_eq!(ledger.state(), owner::State::Open);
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
) -> Result<(), owner::Error> {
    let base = RequestOwner::new(
        17,
        owner::Limits {
            max_pending: 1,
            ..Default::default()
        },
        negotiated(1)?,
        codec::Limits::default(),
        0,
    )?
    .retained_bytes();
    let bytes = codec::encode_request(
        1,
        &read(),
        codec::Limits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let mut ledger = RequestOwner::new(
        17,
        owner::Limits {
            max_pending: 1,
            max_retained_bytes: base + bytes.len() - 1,
            ..Default::default()
        },
        negotiated(1)?,
        codec::Limits::default(),
        0,
    )?;
    assert!(matches!(
        ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?),
        Err(owner::Error::BytesFull)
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
        ledger.receive(17, &malicious, 3, &mut decode_budget)?,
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
    let poll = initiate::CallingCapabilities::default()
        .parameter(initiate::ParameterCbb::Str1)
        .parameter(initiate::ParameterCbb::Str2)
        .parameter(initiate::ParameterCbb::Vnam)
        .parameter(initiate::ParameterCbb::Valt)
        .service(initiate::Service::GetNameList)
        .service(initiate::Service::Read)
        .service(initiate::Service::GetVariableAccessAttributes);
    assert_eq!(poll.parameter_bytes(), [0xf0, 0]);
    assert_eq!(poll.service_bytes(), [0x4a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let reporting = poll
        .parameter(initiate::ParameterCbb::Vlis)
        .service(initiate::Service::Write)
        .service(initiate::Service::GetNamedVariableListAttributes)
        .information_reports();
    assert_eq!(reporting.parameter_bytes(), [0xf1, 0]);
    assert_eq!(
        reporting.service_bytes(),
        [0x4e, 0x08, 0, 0, 0, 0, 0, 0, 0, 0x01, 0]
    );
    let request = peer("initiate_request");
    let independent = initiate::decode(&request, initiate::Limits::default(), &mut budget()?)?;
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
    let mut proposal = initiate::decode(&p, initiate::Limits::default(), &mut budget()?)?;
    let response = initiate::decode(&r, initiate::Limits::default(), &mut budget()?)?;
    proposal.services_supported = ber::BitString::new(0, &[0; 11])?.into();
    assert!(
        Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?
            .supports(initiate::Service::Read)
    );
    assert!(
        Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?
            .supports_information_reports()
    );
    proposal.parameter_support = ber::BitString::new(5, &[0, 0])?.into();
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
        data::decode(&malformed, data::Limits::default(), &mut budget()?),
        Err(ProtocolError::InvalidValue(
            "INTEGER has redundant sign octets"
        ))
    ));
    Ok(())
}

#[test]
fn whole_service_error_is_correlated_without_becoming_a_success_value() -> Result<(), owner::Error>
{
    let mut ledger = make_owner(1)?;
    let ticket = ledger.admit(&read(), 100, 0, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 1)?;
    ledger.written(ticket, 2)?;
    let failure = hex("a20a800101a205a003870103");
    assert!(
        matches!(ledger.receive(17,&failure,3,&mut budget()?)?,ReceiveOutcome::Matched{ticket:actual,pdu:Pdu::ConfirmedError{error:codec::ServiceError{class:7,code:3,..},..}}if actual==ticket)
    );
    assert_eq!(ledger.pending_count(), 0);
    assert_eq!(ledger.state(), owner::State::Open);
    let ticket = ledger.admit(&read(), 100, 4, EncodeLimits::default(), &mut budget()?)?;
    ledger.begin_send(ticket, 5)?;
    ledger.written(ticket, 6)?;
    assert!(matches!(
        ledger.receive(17, &hex("a403850100"), 7, &mut budget()?)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms("uncorrelated MMS Reject")
        }
    ));
    Ok(())
}
#[test]
fn echoed_read_specification_must_match_the_exact_original_object_names() -> Result<(), owner::Error>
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
        codec::Limits::default(),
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
        ledger.receive(17, &response, 3, &mut budget()?)?,
        ReceiveOutcome::CloseRequired {
            reason: ProtocolError::InvalidMms(
                "Read variable specification differs from the request"
            )
        }
    ));
    Ok(())
}
