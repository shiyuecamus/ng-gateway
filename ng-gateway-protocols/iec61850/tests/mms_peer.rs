//! Explicit external-peer exercise, outside the no-IO protocol library.
//! Run with NG_IEC61850_PEER_ADDR pointing at the loopback-only, fixed-commit
//! libIEC61850 v1.6.1 fixture built by tests/fixtures/run_mms_peer.py:
//! cargo test -p ng-proto-iec61850 --test mms_peer -- --ignored
//! This verifies a concrete software peer/profile, not ISO/IEC conformance.

use acse::{Apdu, AssociateRequest, EntityName, External, Limits as AcseLimits};
use association::{Association, ConnectResult, Input, Limits as AssociationLimits, Role, State};
use ber::{DecodeBudget as BerDecodeBudget, Limits};
use bytes::Bytes;
use context::{Limits as ContextLimits, Presentation, Role as ContextRole};
use initiate::{Limits as InitiateLimits, Negotiated, NegotiationLimits};
use mms::{
    Limits as MmsLimits, ObjectClass, ObjectName, ObjectScope, Pdu, Request, Response,
    TypeSpecification, VariableAccess, WriteResult,
};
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
use owner::{Limits as OwnerLimits, State as OwnerState};
use presentation::{
    ConnectRequest, Context, Limits as PresentationLimits, Pdv, Ppdu, Service, UserData,
};
use session::{
    Connection, DecodeBudget as SessionDecodeBudget, EncodeBudget,
    EncodeLimits as SessionEncodeLimits, Limits as SessionLimits, Spdu,
};
use std::{
    borrow::Cow,
    env,
    error::Error,
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    result::Result as GenericResult,
    str as std_str,
    time::{Duration, Instant},
};

type Result<T> = GenericResult<T, Box<dyn Error>>;
fn budget() -> Result<DecodeBudget> {
    Ok(DecodeBudget::new(BudgetLimits::default())?)
}
fn element(bytes: &[u8]) -> Result<Element<'_>> {
    let mut budget = BerDecodeBudget::new(Limits::default())?;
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
        .map(|hex| Ok(u8::from_str_radix(std_str::from_utf8(hex)?, 16)?))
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
fn session_bytes(spdu: Spdu<'_>) -> Result<Bytes> {
    Ok(session::encode_tsdu(
        spdu,
        &mut EncodeBudget::new(SessionEncodeLimits::default())?,
    )?)
}
fn presentation_bytes(ppdu: &Ppdu<'_>, service: Service) -> Result<Bytes> {
    Ok(presentation::encode(
        ppdu,
        service,
        PresentationLimits::default(),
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
    let address: SocketAddr = env::var("NG_IEC61850_PEER_ADDR")?.parse()?;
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
    let proposal = initiate::decode(&proposal_wire, InitiateLimits::default(), &mut budget()?)?;
    let initiate_bytes = initiate::encode(
        &proposal,
        InitiateLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let request = AssociateRequest {
        version_one: true,
        application_context: ObjectIdentifier::new(&[0x28, 0xca, 0x22, 2, 3])?,
        called: EntityName::default(),
        calling: EntityName::default(),
        implementation_information: None,
        information: vec![External {
            direct_reference: None,
            indirect_reference: Some(3),
            descriptor: None,
            encoding: EmbeddedValue::SingleAsn1(element(&initiate_bytes)?),
        }],
    };
    let mut association = Association::new(Role::Initiator, AssociationLimits::default(), 0)?;
    association.step(Input::Associate(&request), now(origin)?)?;
    let aarq = acse::encode(
        &Apdu::AssociateRequest(request),
        AcseLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let transfer = ObjectIdentifier::new(&[0x51, 1])?;
    let cp = ConnectRequest {
        version_one: true,
        calling_selector: Some(Cow::Borrowed(&[0, 0, 0, 1])),
        called_selector: Some(Cow::Borrowed(&[0, 0, 0, 1])),
        user_session_requirements: None,
        contexts: vec![
            Context {
                id: 1,
                abstract_syntax: ObjectIdentifier::new(&[0x52, 1, 0, 1])?,
                transfer_syntaxes: vec![transfer.clone()],
            },
            Context {
                id: 3,
                abstract_syntax: ObjectIdentifier::new(&[0x28, 0xca, 0x22, 2, 1])?,
                transfer_syntaxes: vec![transfer],
            },
        ],
        user_data: Some(UserData::Fully(vec![Pdv {
            transfer_syntax: None,
            context_id: 1,
            value: EmbeddedValue::SingleAsn1(element(&aarq)?),
        }])),
    };
    let mut presentation = Presentation::new(ContextRole::Initiator, ContextLimits::default(), 0)?;
    presentation.propose(&cp, false, now(origin)?)?;
    let encoded_cp = presentation_bytes(&Ppdu::ConnectRequest(cp), Service::ConnectRequest)?;
    let mut connection = Connection::duplex_v2(&encoded_cp);
    connection.calling_selector = Some(&[0, 1]);
    connection.called_selector = Some(&[0, 1]);
    link.send(
        session_bytes(Spdu::Connect(connection))?,
        Instant::now() + Duration::from_secs(3),
    )?;
    let accepted = link.tsdu()?;
    let Spdu::Accept(accept) = session::decode_tsdu(
        &accepted,
        &mut SessionDecodeBudget::new(SessionLimits::default())?,
    )?
    else {
        return Err("expected Session AC".into());
    };
    let mut nested_budget = budget()?;
    let Ppdu::ConnectAccept(mut cpa) = presentation::decode(
        accept.user_data,
        Service::ConnectAccepted,
        PresentationLimits::default(),
        &mut nested_budget,
    )?
    else {
        return Err("expected CPA".into());
    };
    presentation.accept(&cpa, true, now(origin)?)?;
    let Some(UserData::Fully(mut values)) = cpa.user_data.take() else {
        return Err("expected AARE in full presentation data".into());
    };
    if values.len() != 1 || values[0].context_id != 1 {
        return Err("AARE presentation context mismatch".into());
    }
    let EmbeddedValue::SingleAsn1(aare) = values.remove(0).value else {
        return Err("AARE encoding mismatch".into());
    };
    let Apdu::AssociateResponse(mut aare) =
        acse::decode_element(aare, AcseLimits::default(), &mut nested_budget)?
    else {
        return Err("expected AARE".into());
    };
    association.step(
        Input::ConnectConfirmation {
            result: ConnectResult::Accepted,
            response: Some(&aare),
        },
        now(origin)?,
    )?;
    assert_eq!(association.state(), State::Associated);
    if aare.information.len() != 1 || aare.information[0].indirect_reference != Some(3) {
        return Err("MMS Initiate EXTERNAL context mismatch".into());
    }
    let EmbeddedValue::SingleAsn1(response) = aare.information.remove(0).encoding else {
        return Err("MMS Initiate encoding mismatch".into());
    };
    let response =
        initiate::decode_element(response, InitiateLimits::default(), &mut nested_budget)?;
    let negotiated = Negotiated::from_response(&proposal, &response, NegotiationLimits::default())?;
    let mut owner = RequestOwner::new(
        1,
        OwnerLimits::default(),
        negotiated,
        MmsLimits::default(),
        now(origin)?,
    )?;
    let edition = env::var("NG_IEC61850_PEER_EDITION")?;
    let mut rcb_layout = None::<RcbLayout>;
    let mut urcb_layout = None::<RcbLayout>;
    let requests = [
        Request::GetNameList {
            class: ObjectClass::Domain,
            scope: ObjectScope::Vmd,
            continue_after: None,
        },
        Request::GetVariableAccessAttributes(ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$ST$Mod"),
        }),
        Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![
                    ObjectName::Domain {
                        domain: Cow::Borrowed("SampleIEDDevice1"),
                        item: Cow::Borrowed("LLN0$ST$Mod"),
                    },
                    ObjectName::Domain {
                        domain: Cow::Borrowed("SampleIEDDevice1"),
                        item: Cow::Borrowed("no_such_variable"),
                    },
                ]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
        Request::GetVariableAccessAttributes(ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$BR$LLN0_Events_BuffRep01"),
        }),
        Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$BR$LLN0_Events_BuffRep01"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
        Request::GetNamedVariableListAttributes(ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$dataset1"),
        }),
        Request::Read {
            specification_with_result: false,
            access: VariableAccess::Named(ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Borrowed("LLN0$dataset1"),
            }),
        },
        Request::Read {
            specification_with_result: true,
            access: VariableAccess::Named(ObjectName::Domain {
                domain: Cow::Borrowed("SampleIEDDevice1"),
                item: Cow::Borrowed("LLN0$dataset1"),
            }),
        },
        Request::Write {
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$CF$Mod$ctlModel"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
            values: vec![Data::Integer(1)],
        },
        Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$CF$Mod$ctlModel"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
        Request::Write {
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed("SampleIEDDevice1"),
                    item: Cow::Borrowed("LLN0$ST$Mod$q"),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
            values: vec![Data::Integer(1)],
        },
        Request::GetVariableAccessAttributes(ObjectName::Domain {
            domain: Cow::Borrowed("SampleIEDDevice1"),
            item: Cow::Borrowed("LLN0$RP$unbufEV1"),
        }),
        Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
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
        let data = UserData::Fully(vec![Pdv {
            transfer_syntax: None,
            context_id: 3,
            value: EmbeddedValue::SingleAsn1(element(&lease.bytes)?),
        }]);
        presentation.validate_user_data(&data, now(origin)?)?;
        let bytes = presentation_bytes(&Ppdu::Data(data), Service::Data { simple: false })?;
        link.send(
            session_bytes(Spdu::Data(&bytes))?,
            origin + Duration::from_millis(lease.deadline_ms),
        )?;
        owner.written(ticket, now(origin)?)?;
        let received = link.tsdu()?;
        let Spdu::Data(received_mms) = session::decode_tsdu(
            &received,
            &mut SessionDecodeBudget::new(SessionLimits::default())?,
        )?
        else {
            return Err("expected Session data".into());
        };
        let mut nested_budget = budget()?;
        let Ppdu::Data(data) = presentation::decode(
            received_mms,
            Service::Data { simple: false },
            PresentationLimits::default(),
            &mut nested_budget,
        )?
        else {
            return Err("expected presentation data".into());
        };
        presentation.validate_user_data(&data, now(origin)?)?;
        let UserData::Fully(mut values) = data else {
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
            pdu: Pdu::Response { service, .. },
        } = owner.receive(1, raw, now(origin)?, &mut nested_budget)?
        else {
            return Err("MMS response was not correlated".into());
        };
        assert_eq!(actual, ticket);
        match (index, service) {
            (0, Response::GetNameList { names, .. }) => {
                assert!(names.iter().any(|name| name == "SampleIEDDevice1"))
            }
            (
                1,
                Response::GetVariableAccessAttributes {
                    specification: TypeSpecification::Structure { components, .. },
                    ..
                },
            ) => assert_eq!(components.len(), 2),
            (2, Response::Read { results, .. }) => {
                assert_eq!(results.len(), 2);
                assert!(matches!(results[0], AccessResult::Success(_)));
                assert!(matches!(
                    results[1],
                    AccessResult::Failure(AccessError::ObjectNonExistent)
                ));
            }
            (3, Response::GetVariableAccessAttributes { specification, .. }) => {
                let layout = RcbLayout::from_type(RcbKind::Buffered, &specification)?;
                assert_eq!(layout.has_reservation_time(), edition != "ed1");
                rcb_layout = Some(layout);
            }
            (4, Response::Read { results, .. }) => {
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
                Response::GetNamedVariableListAttributes {
                    deletable,
                    variables,
                },
            ) => {
                assert!(!deletable);
                assert_eq!(variables.len(), 3);
            }
            (6, Response::Read { results, .. }) => {
                assert_eq!(results.len(), 3);
                assert!(matches!(results[0], AccessResult::Success(_)));
                assert!(results[1..].iter().all(|result| matches!(
                    result,
                    AccessResult::Failure(AccessError::AccessDenied)
                )));
            }
            (7, Response::Read { access, results }) => {
                assert!(matches!(
                    access,
                    Some(VariableAccess::Named(ObjectName::Domain { domain, item }))
                        if domain == "SampleIEDDevice1" && item == "LLN0$dataset1"
                ));
                assert_eq!(results.len(), 3);
            }
            (8, Response::Write { results }) => {
                assert_eq!(results, [WriteResult::Success]);
            }
            (9, Response::Read { results, .. }) => {
                assert!(matches!(
                    results.as_slice(),
                    [AccessResult::Success(Data::Integer(1))]
                ));
            }
            (10, Response::Write { results }) => {
                assert_eq!(
                    results,
                    [WriteResult::Failure(AccessError::TypeInconsistent)]
                );
            }
            (11, Response::GetVariableAccessAttributes { specification, .. }) => {
                let layout = RcbLayout::from_type(RcbKind::Unbuffered, &specification)?;
                assert!(!layout.has_reservation_time());
                urcb_layout = Some(layout);
            }
            (12, Response::Read { results, .. }) => {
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
    assert_eq!(owner.state(), OwnerState::Closed);
    Ok(())
}
