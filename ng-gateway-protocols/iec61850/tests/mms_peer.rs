//! Explicit external-peer exercise, outside the no-IO protocol library.
//! Run with NG_IEC61850_PEER_ADDR pointing at the loopback-only, fixed-commit
//! libIEC61850 v1.6.1 fixture built by tests/fixtures/run_mms_peer.py:
//! cargo test -p ng-proto-iec61850 --test mms_peer -- --ignored
//! This verifies a concrete software peer/profile, not ISO/IEC conformance.

use bytes::Bytes;
use ng_proto_iec61850::{
    acse::{codec as acse, machine as association},
    asn1::{DecodeBudget, EmbeddedValue, Limits as BudgetLimits, ObjectIdentifier},
    ber::{self, Element, EncodeLimits, Reader},
    mms::{
        codec as mms,
        data::{AccessError, AccessResult, Data},
        initiate,
        owner::{self, ReceiveOutcome, RequestOwner},
        report::rcb::{Kind as RcbKind, Layout as RcbLayout},
    },
    presentation::{codec as presentation, machine as context},
    session::codec as session,
    transport::{Connect, Reassembler, Tpdu, TpduSize, TpktDecoder, TransportLimits},
};
use std::{
    borrow::Cow,
    error::Error,
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
fn budget() -> Result<DecodeBudget> {
    Ok(DecodeBudget::new(BudgetLimits::default())?)
}
fn element(bytes: &[u8]) -> Result<Element<'_>> {
    let mut budget = ber::DecodeBudget::new(ber::Limits::default())?;
    let mut reader = Reader::new(bytes, &mut budget)?;
    let value = reader.read()?.ok_or("empty test ASN.1 value")?;
    reader.finish()?;
    Ok(value)
}
fn fixture(name: &str) -> Result<Vec<u8>> {
    let row = include_str!("fixtures/mms_peer_vectors.txt")
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .ok_or("missing peer fixture")?;
    row.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|hex| Ok(u8::from_str_radix(std::str::from_utf8(hex)?, 16)?))
        .collect()
}
struct Link {
    stream: TcpStream,
    decoder: TpktDecoder,
    size: TpduSize,
}
impl Link {
    fn next(&mut self) -> Result<Tpdu> {
        loop {
            if let Some(packet) = self.decoder.next_packet()? {
                return Ok(Tpdu::decode(packet)?);
            }
            let mut data = [0; 4096];
            let count = self.stream.read(&mut data)?;
            if count == 0 {
                return Err("peer closed transport".into());
            }
            self.decoder.push(&data[..count])?;
        }
    }
    fn tsdu(&mut self) -> Result<Bytes> {
        let mut reassembly = Reassembler::new(TransportLimits::default())?;
        loop {
            let Tpdu::Data {
                end_of_tsdu,
                payload,
            } = self.next()?
            else {
                return Err("peer did not send COTP DT".into());
            };
            if let Some(value) = reassembly.push(end_of_tsdu, payload)? {
                return Ok(value);
            }
        }
    }
    fn send(&mut self, data: Bytes, deadline: Instant) -> Result<()> {
        let chunks = data.chunks(self.size.max_payload()?);
        let count = chunks.len();
        for (index, chunk) in chunks.enumerate() {
            if Instant::now() >= deadline {
                return Err("test writer deadline elapsed".into());
            }
            let packet = Tpdu::Data {
                end_of_tsdu: index + 1 == count,
                payload: Bytes::copy_from_slice(chunk),
            }
            .encode_tpkt(self.size)?;
            self.stream.write_all(&packet)?;
        }
        self.stream.flush()?;
        if Instant::now() >= deadline {
            return Err("test write finished after deadline".into());
        }
        Ok(())
    }
}
fn session_bytes(spdu: session::Spdu<'_>) -> Result<Bytes> {
    Ok(session::encode_tsdu(
        spdu,
        &mut session::EncodeBudget::new(session::EncodeLimits::default())?,
    )?)
}
fn presentation_bytes(
    ppdu: &presentation::Ppdu<'_>,
    service: presentation::Service,
) -> Result<Bytes> {
    Ok(presentation::encode(
        ppdu,
        service,
        presentation::Limits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?)
}
fn now(origin: Instant) -> Result<u64> {
    Ok(u64::try_from(origin.elapsed().as_millis())?)
}
#[test]
#[ignore = "requires explicitly started external libIEC61850 peer; exercised separately"]
fn our_osi_mms_client_reads_writes_and_verifies_the_independent_tcp_peer() -> Result<()> {
    let address: SocketAddr = std::env::var("NG_IEC61850_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err("the external test peer must be loopback".into());
    }
    let origin = Instant::now();
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let proposed_transport = Connect {
        source_reference: 1,
        tpdu_size: TpduSize::Explicit(10),
        calling_selector: Some(Bytes::from_static(&[0, 1])),
        called_selector: Some(Bytes::from_static(&[0, 1])),
        ..Default::default()
    };
    let mut link = Link {
        stream,
        decoder: TpktDecoder::new(128 * 1024, TpduSize::Default)?,
        size: TpduSize::Default,
    };
    link.stream.write_all(
        &Tpdu::ConnectionRequest(proposed_transport.clone()).encode_tpkt(TpduSize::Default)?,
    )?;
    let Tpdu::ConnectionConfirm(confirmed) = link.next()? else {
        return Err("expected COTP CC".into());
    };
    confirmed.validate_confirmation(&proposed_transport)?;
    link.size = confirmed.tpdu_size;
    link.decoder.set_negotiated_size(link.size)?;
    // These explicit selectors/OIDs belong only to this reference-peer test profile.
    let proposal_wire = fixture("initiate_request")?;
    let proposal = initiate::decode(&proposal_wire, initiate::Limits::default(), &mut budget()?)?;
    let initiate_bytes = initiate::encode(
        &proposal,
        initiate::Limits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let request = acse::AssociateRequest {
        version_one: true,
        application_context: ObjectIdentifier::new(&[0x28, 0xca, 0x22, 2, 3])?,
        called: acse::EntityName::default(),
        calling: acse::EntityName::default(),
        implementation_information: None,
        information: vec![acse::External {
            direct_reference: None,
            indirect_reference: Some(3),
            descriptor: None,
            encoding: EmbeddedValue::SingleAsn1(element(&initiate_bytes)?),
        }],
    };
    let mut association = association::Association::new(
        association::Role::Initiator,
        association::Limits::default(),
        0,
    )?;
    association.step(association::Input::Associate(&request), now(origin)?)?;
    let aarq = acse::encode(
        &acse::Apdu::AssociateRequest(request),
        acse::Limits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let transfer = ObjectIdentifier::new(&[0x51, 1])?;
    let cp = presentation::ConnectRequest {
        version_one: true,
        calling_selector: Some(Cow::Borrowed(&[0, 0, 0, 1])),
        called_selector: Some(Cow::Borrowed(&[0, 0, 0, 1])),
        user_session_requirements: None,
        contexts: vec![
            presentation::Context {
                id: 1,
                abstract_syntax: ObjectIdentifier::new(&[0x52, 1, 0, 1])?,
                transfer_syntaxes: vec![transfer.clone()],
            },
            presentation::Context {
                id: 3,
                abstract_syntax: ObjectIdentifier::new(&[0x28, 0xca, 0x22, 2, 1])?,
                transfer_syntaxes: vec![transfer],
            },
        ],
        user_data: Some(presentation::UserData::Fully(vec![presentation::Pdv {
            transfer_syntax: None,
            context_id: 1,
            value: EmbeddedValue::SingleAsn1(element(&aarq)?),
        }])),
    };
    let mut presentation =
        context::Presentation::new(context::Role::Initiator, context::Limits::default(), 0)?;
    presentation.propose(&cp, false, now(origin)?)?;
    let encoded_cp = presentation_bytes(
        &presentation::Ppdu::ConnectRequest(cp),
        presentation::Service::ConnectRequest,
    )?;
    let mut connection = session::Connection::duplex_v2(&encoded_cp);
    connection.calling_selector = Some(&[0, 1]);
    connection.called_selector = Some(&[0, 1]);
    link.send(
        session_bytes(session::Spdu::Connect(connection))?,
        Instant::now() + Duration::from_secs(3),
    )?;
    let accepted = link.tsdu()?;
    let session::Spdu::Accept(accept) = session::decode_tsdu(
        &accepted,
        &mut session::DecodeBudget::new(session::Limits::default())?,
    )?
    else {
        return Err("expected Session AC".into());
    };
    let mut nested_budget = budget()?;
    let presentation::Ppdu::ConnectAccept(mut cpa) = presentation::decode(
        accept.user_data,
        presentation::Service::ConnectAccepted,
        presentation::Limits::default(),
        &mut nested_budget,
    )?
    else {
        return Err("expected CPA".into());
    };
    presentation.accept(&cpa, true, now(origin)?)?;
    let Some(presentation::UserData::Fully(mut values)) = cpa.user_data.take() else {
        return Err("expected AARE in full presentation data".into());
    };
    if values.len() != 1 || values[0].context_id != 1 {
        return Err("AARE presentation context mismatch".into());
    }
    let EmbeddedValue::SingleAsn1(aare) = values.remove(0).value else {
        return Err("AARE encoding mismatch".into());
    };
    let acse::Apdu::AssociateResponse(mut aare) =
        acse::decode_element(aare, acse::Limits::default(), &mut nested_budget)?
    else {
        return Err("expected AARE".into());
    };
    association.step(
        association::Input::ConnectConfirmation {
            result: association::ConnectResult::Accepted,
            response: Some(&aare),
        },
        now(origin)?,
    )?;
    assert_eq!(association.state(), association::State::Associated);
    if aare.information.len() != 1 || aare.information[0].indirect_reference != Some(3) {
        return Err("MMS Initiate EXTERNAL context mismatch".into());
    }
    let EmbeddedValue::SingleAsn1(response) = aare.information.remove(0).encoding else {
        return Err("MMS Initiate encoding mismatch".into());
    };
    let response =
        initiate::decode_element(response, initiate::Limits::default(), &mut nested_budget)?;
    let negotiated = initiate::Negotiated::from_response(
        &proposal,
        &response,
        initiate::NegotiationLimits::default(),
    )?;
    let mut owner = RequestOwner::new(
        1,
        owner::Limits::default(),
        negotiated,
        mms::Limits::default(),
        now(origin)?,
    )?;
    let edition = std::env::var("NG_IEC61850_PEER_EDITION")?;
    let mut rcb_layout = None::<RcbLayout>;
    let mut urcb_layout = None::<RcbLayout>;
    let requests = [
        mms::Request::GetNameList {
            class: mms::ObjectClass::Domain,
            scope: mms::ObjectScope::Vmd,
            continue_after: None,
        },
        mms::Request::GetVariableAccessAttributes(mms::ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$ST$Mod"),
        }),
        mms::Request::Read {
            specification_with_result: false,
            access: mms::VariableAccess::Explicit(
                vec![
                    mms::ObjectName::Domain {
                        domain: Cow::Borrowed("SampleIEDDevice1"),
                        item: Cow::Borrowed("LLN0$ST$Mod"),
                    },
                    mms::ObjectName::Domain {
                        domain: Cow::Borrowed("SampleIEDDevice1"),
                        item: Cow::Borrowed("no_such_variable"),
                    },
                ]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
        mms::Request::GetVariableAccessAttributes(mms::ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$BR$LLN0_Events_BuffRep01"),
        }),
        mms::Request::Read {
            specification_with_result: false,
            access: mms::VariableAccess::Explicit(
                vec![mms::ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$BR$LLN0_Events_BuffRep01"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
        mms::Request::GetNamedVariableListAttributes(mms::ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$dataset1"),
        }),
        mms::Request::Read {
            specification_with_result: false,
            access: mms::VariableAccess::Named(mms::ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Borrowed("LLN0$dataset1"),
            }),
        },
        mms::Request::Read {
            specification_with_result: true,
            access: mms::VariableAccess::Named(mms::ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Borrowed("LLN0$dataset1"),
            }),
        },
        mms::Request::Write {
            access: mms::VariableAccess::Explicit(
                vec![mms::ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$CF$Mod$ctlModel"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
            values: vec![Data::Integer(1)],
        },
        mms::Request::Read {
            specification_with_result: false,
            access: mms::VariableAccess::Explicit(
                vec![mms::ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$CF$Mod$ctlModel"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
        mms::Request::Write {
            access: mms::VariableAccess::Explicit(
                vec![mms::ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$ST$Mod$q"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
            values: vec![Data::Integer(1)],
        },
        mms::Request::GetVariableAccessAttributes(mms::ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$RP$unbufEV1"),
        }),
        mms::Request::Read {
            specification_with_result: false,
            access: mms::VariableAccess::Explicit(
                vec![mms::ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$RP$unbufEV1"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
    ];
    for (index, request) in requests.iter().enumerate() {
        let deadline = now(origin)?
            .checked_add(2000)
            .ok_or("test deadline overflow")?;
        let ticket = owner.admit(
            request,
            deadline,
            now(origin)?,
            EncodeLimits::default(),
            &mut budget()?,
        )?;
        let lease = owner.begin_send(ticket, now(origin)?)?;
        let data = presentation::UserData::Fully(vec![presentation::Pdv {
            transfer_syntax: None,
            context_id: 3,
            value: EmbeddedValue::SingleAsn1(element(&lease.bytes)?),
        }]);
        presentation.validate_user_data(&data, now(origin)?)?;
        let bytes = presentation_bytes(
            &presentation::Ppdu::Data(data),
            presentation::Service::Data { simple: false },
        )?;
        link.send(
            session_bytes(session::Spdu::Data(&bytes))?,
            origin + Duration::from_millis(lease.deadline_ms),
        )?;
        owner.written(ticket, now(origin)?)?;
        let received = link.tsdu()?;
        let session::Spdu::Data(received_mms) = session::decode_tsdu(
            &received,
            &mut session::DecodeBudget::new(session::Limits::default())?,
        )?
        else {
            return Err("expected Session data".into());
        };
        let mut nested_budget = budget()?;
        let presentation::Ppdu::Data(data) = presentation::decode(
            received_mms,
            presentation::Service::Data { simple: false },
            presentation::Limits::default(),
            &mut nested_budget,
        )?
        else {
            return Err("expected presentation data".into());
        };
        presentation.validate_user_data(&data, now(origin)?)?;
        let presentation::UserData::Fully(mut values) = data else {
            return Err("expected fully encoded response".into());
        };
        if values.len() != 1 || values[0].context_id != 3 {
            return Err("MMS response context mismatch".into());
        }
        let EmbeddedValue::SingleAsn1(response) = values.remove(0).value else {
            return Err("MMS response encoding mismatch".into());
        };
        let range = response.offset
            ..response
                .offset
                .checked_add(response.encoded_len)
                .ok_or("source bound overflow")?;
        let raw = received_mms.get(range).ok_or("MMS source bounds invalid")?;
        let ReceiveOutcome::Matched {
            ticket: actual,
            pdu: mms::Pdu::Response { service, .. },
        } = owner.receive(1, raw, now(origin)?, &mut nested_budget)?
        else {
            return Err("MMS response was not correlated".into());
        };
        assert_eq!(actual, ticket);
        match (index, service) {
            (0, mms::Response::GetNameList { names, .. }) => {
                assert!(names.iter().any(|name| name == "SampleIEDDevice1"))
            }
            (
                1,
                mms::Response::GetVariableAccessAttributes {
                    specification: mms::TypeSpecification::Structure { components, .. },
                    ..
                },
            ) => assert_eq!(components.len(), 2),
            (2, mms::Response::Read { results, .. }) => {
                assert_eq!(results.len(), 2);
                assert!(matches!(results[0], AccessResult::Success(_)));
                assert!(matches!(
                    results[1],
                    AccessResult::Failure(AccessError::ObjectNonExistent)
                ));
            }
            (3, mms::Response::GetVariableAccessAttributes { specification, .. }) => {
                let layout = RcbLayout::from_type(RcbKind::Buffered, &specification)?;
                assert_eq!(layout.has_reservation_time(), edition != "ed1");
                rcb_layout = Some(layout);
            }
            (4, mms::Response::Read { results, .. }) => {
                let [AccessResult::Success(value)] = results.as_slice() else {
                    return Err("RCB Read did not return one structure".into());
                };
                let layout = rcb_layout.as_ref().ok_or("RCB attributes were not read")?;
                let state = layout.read(value)?;
                assert_eq!(state.report_id, "LLN0$RP$brcbEV1");
                assert_eq!(state.data_set, "SampleIEDDevice1/LLN0$dataset1");
                assert_eq!(state.conf_rev, 1);
                assert_eq!(
                    state.reservation_time_seconds,
                    (edition != "ed1").then_some(0)
                );
                state.validate_reporting_options()?;
            }
            (
                5,
                mms::Response::GetNamedVariableListAttributes {
                    deletable,
                    variables,
                },
            ) => {
                assert!(!deletable);
                assert_eq!(variables.len(), 3);
            }
            (6, mms::Response::Read { results, .. }) => {
                assert_eq!(results.len(), 3);
                assert!(matches!(results[0], AccessResult::Success(_)));
                assert!(results[1..].iter().all(|result| matches!(
                    result,
                    AccessResult::Failure(AccessError::AccessDenied)
                )));
            }
            (7, mms::Response::Read { access, results }) => {
                assert!(matches!(
                    access,
                    Some(mms::VariableAccess::Named(mms::ObjectName::Domain { domain, item }))
                        if domain == "SampleIEDDevice1" && item == "LLN0$dataset1"
                ));
                assert_eq!(results.len(), 3);
            }
            (8, mms::Response::Write { results }) => {
                assert_eq!(results, [mms::WriteResult::Success]);
            }
            (9, mms::Response::Read { results, .. }) => {
                assert!(matches!(
                    results.as_slice(),
                    [AccessResult::Success(Data::Integer(1))]
                ));
            }
            (10, mms::Response::Write { results }) => {
                assert_eq!(
                    results,
                    [mms::WriteResult::Failure(AccessError::TypeInconsistent)]
                );
            }
            (11, mms::Response::GetVariableAccessAttributes { specification, .. }) => {
                let layout = RcbLayout::from_type(RcbKind::Unbuffered, &specification)?;
                assert!(!layout.has_reservation_time());
                urcb_layout = Some(layout);
            }
            (12, mms::Response::Read { results, .. }) => {
                let [AccessResult::Success(value)] = results.as_slice() else {
                    return Err("URCB Read did not return one structure".into());
                };
                let layout = urcb_layout
                    .as_ref()
                    .ok_or("URCB attributes were not read")?;
                let state = layout.read(value)?;
                assert_eq!(state.report_id, "LLN0$RP$urcbEV1");
                assert_eq!(state.data_set, "SampleIEDDevice1/LLN0$dataset1");
                assert_eq!(state.conf_rev, 1);
                assert_eq!(state.reservation, Some(false));
                state.validate_reporting_options()?;
            }
            _ => return Err("MMS peer returned a different service/data shape".into()),
        }
    }
    link.stream.shutdown(Shutdown::Both)?;
    drop(link);
    assert!(owner.transport_closed()?.is_empty());
    assert_eq!(owner.state(), owner::State::Closed);
    Ok(())
}
