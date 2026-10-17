use ng_proto_iec61850::{
    error::ProtocolError,
    session::{
        codec::{
            decode_tsdu, encode_tsdu, Abort, Connection, DecodeBudget, EncodeBudget, EncodeLimits,
            Limits, Refusal, Spdu,
        },
        machine::{Indication, Input, Role, Session, State},
    },
};

// Hand-assembled from X.225 (11/1995) Tables 11/14 and §8.2.5, not another stack.
const CN: &[u8] = &[
    0x0d, 0x0c, 0x05, 0x06, 0x13, 0x01, 0x00, 0x16, 0x01, 0x02, 0x14, 0x02, 0x00, 0x02,
];
const AC: &[u8] = &[
    0x0e, 0x0c, 0x05, 0x06, 0x13, 0x01, 0x00, 0x16, 0x01, 0x02, 0x14, 0x02, 0x00, 0x02,
];
const FN: &[u8] = &[0x09, 0x03, 0x11, 0x01, 0x01];
const DN: &[u8] = &[0x0a, 0x00];
const AB: &[u8] = &[0x19, 0x03, 0x11, 0x01, 0x03];
const AA: &[u8] = &[0x1a, 0x00];

fn decode(input: &[u8]) -> Result<Spdu<'_>, ProtocolError> {
    decode_tsdu(input, &mut DecodeBudget::new(Limits::default())?)
}
fn encode(spdu: Spdu<'_>) -> Result<bytes::Bytes, ProtocolError> {
    encode_tsdu(spdu, &mut EncodeBudget::new(EncodeLimits::default())?)
}
fn receive<'a>(
    session: &mut Session,
    now: u64,
    bytes: &'a [u8],
) -> Result<ng_proto_iec61850::session::machine::Outcome<'a>, ProtocolError> {
    session.receive(now, bytes, &mut DecodeBudget::new(Limits::default())?)
}
fn connected() -> Result<(Session, Session), ProtocolError> {
    let mut caller = Session::new(Role::Initiator, 100, 0)?;
    let mut called = Session::new(Role::Responder, 100, 0)?;
    let request = caller.step(0, Input::Connect(Connection::duplex_v2(&[])))?;
    assert_eq!(
        request.outgoing,
        Some(Spdu::Connect(Connection::duplex_v2(&[])))
    );
    assert!(matches!(
        receive(&mut called, 1, CN)?.indication,
        Some(Indication::ConnectRequested(_))
    ));
    called.step(2, Input::Accept(Connection::duplex_v2(&[])))?;
    assert!(matches!(
        receive(&mut caller, 3, AC)?.indication,
        Some(Indication::Connected(_))
    ));
    assert_eq!(caller.next_deadline(), None);
    Ok((caller, called))
}

#[test]
fn normative_control_vectors_encode_and_decode_exactly() -> Result<(), ProtocolError> {
    let user_abort = Abort {
        release_transport: true,
        user_abort: true,
        protocol_error: false,
        unspecified: false,
        implementation_restriction: false,
        reflected_parameters: &[],
        user_data: &[],
    };
    for (wire, expected) in [
        (CN, Spdu::Connect(Connection::duplex_v2(&[]))),
        (AC, Spdu::Accept(Connection::duplex_v2(&[]))),
        (
            FN,
            Spdu::Finish {
                release_transport: true,
                user_data: &[],
            },
        ),
        (DN, Spdu::Disconnect(&[])),
        (AB, Spdu::Abort(user_abort)),
        (AA, Spdu::AbortAccept),
    ] {
        assert_eq!(decode(wire)?, expected);
        assert_eq!(encode(expected)?.as_ref(), wire);
    }
    let selectors = [
        0x0d, 0x14, 5, 6, 19, 1, 0, 22, 1, 2, 20, 2, 0, 2, 51, 2, 0, 1, 52, 2, 0, 2,
    ];
    let Spdu::Connect(connection) = decode(&selectors)? else {
        return Err(ProtocolError::InvalidSession("test CN not decoded"));
    };
    assert_eq!(connection.calling_selector, Some(&[0, 1][..]));
    assert_eq!(connection.called_selector, Some(&[0, 2][..]));
    assert_eq!(encode(Spdu::Connect(connection))?.as_ref(), &selectors);
    Ok(())
}

#[test]
fn dt_requires_category_zero_prefix_and_keeps_payload_outside_li() -> Result<(), ProtocolError> {
    let wire = [1, 0, 1, 0, 0xde, 0xad];
    assert_eq!(decode(&wire)?, Spdu::Data(&wire[4..]));
    assert_eq!(encode(Spdu::Data(&[0xde, 0xad]))?.as_ref(), &wire);
    assert_eq!(decode(&[1, 0])?, Spdu::EmptyGiveTokens);
    assert_eq!(
        decode(&[1, 0, 1, 0]),
        Err(ProtocolError::InvalidSession(
            "DT user information is absent"
        ))
    );
    assert!(matches!(
        decode(&[1, 0, 0xde, 0xad]),
        Err(ProtocolError::Truncated { .. })
    ));
    assert_eq!(
        decode(&[1, 0, 1, 3, 25, 1, 3, 7]),
        Err(ProtocolError::UnsupportedSession("segmented session data"))
    );
    assert_eq!(
        decode(&[1, 3, 16, 1, 1, 1, 0, 7]),
        Err(ProtocolError::UnsupportedSession("token management"))
    );
    Ok(())
}

#[test]
fn canonical_li_and_cn_extended_data_boundaries() -> Result<(), ProtocolError> {
    for size in [254, 255, 512, 513, 10240] {
        let data = vec![0xa5; size];
        let encoded = encode(Spdu::Connect(Connection::duplex_v2(&data)))?;
        assert_eq!(encoded[1], 255); // Complete CN parameter body exceeds 254.
        assert_eq!(
            usize::from(u16::from_be_bytes([encoded[2], encoded[3]])),
            encoded.len() - 4
        );
        assert_eq!(encoded[16], if size <= 512 { 193 } else { 194 });
        let Spdu::Connect(decoded) = decode(&encoded)? else {
            return Err(ProtocolError::InvalidSession("test CN missing"));
        };
        assert_eq!(decoded.user_data, data);
    }
    let mut accept_v1 = Connection::duplex_v2(&[0; 513]);
    accept_v1.versions = 3;
    assert_eq!(
        encode(Spdu::Accept(accept_v1)),
        Err(ProtocolError::LimitExceeded {
            resource: "v1 user data",
            limit: 512
        })
    );
    assert_eq!(
        decode(&[26, 255, 0, 0]),
        Err(ProtocolError::InvalidSession("noncanonical three-octet LI"))
    );
    assert_eq!(
        decode(&[26, 255, 0]),
        Err(ProtocolError::Truncated { offset: 2 })
    );
    assert!(matches!(
        encode(Spdu::Connect(Connection::duplex_v2(&vec![0; 10241]))),
        Err(ProtocolError::LimitExceeded {
            resource: "CN extended user data",
            limit: 10240
        })
    ));
    let mut v1 = Connection::duplex_v2(&[0; 513]);
    v1.versions = 3;
    assert_eq!(
        encode(Spdu::Connect(v1)),
        Err(ProtocolError::InvalidSession(
            "extended CN data cannot offer v1"
        ))
    );
    Ok(())
}

#[test]
fn every_cn_prefix_is_incomplete_and_suffixes_are_not_ignored() -> Result<(), ProtocolError> {
    for length in 0..CN.len() {
        assert!(
            matches!(decode(&CN[..length]), Err(ProtocolError::Truncated { .. })),
            "prefix length {length}"
        );
    }
    let mut input = CN.to_vec();
    input.push(0);
    assert_eq!(
        decode(&input),
        Err(ProtocolError::TrailingData { offset: CN.len() })
    );
    assert_eq!(
        decode(&[13, 4, 5, 2, 19, 1]),
        Err(ProtocolError::Truncated { offset: 2 })
    );
    Ok(())
}

#[test]
fn parameters_are_ordered_unique_and_group_mandatory_fields_are_checked(
) -> Result<(), ProtocolError> {
    for bytes in [
        &[13, 6, 20, 2, 0, 2, 5, 0][..],
        &[13, 8, 20, 2, 0, 2, 20, 2, 0, 2][..],
        &[13, 10, 5, 8, 19, 1, 0, 19, 1, 0, 22, 0][..],
    ] {
        assert_eq!(
            decode(bytes),
            Err(ProtocolError::InvalidSession(
                "parameters are duplicated or out of order"
            ))
        );
    }
    assert_eq!(
        decode(&[13, 5, 5, 3, 22, 1, 2]),
        Err(ProtocolError::InvalidSession(
            "Connect/Accept Item lacks mandatory options or version"
        ))
    );
    assert_eq!(
        decode(&[13, 4, 5, 2, 19, 0]),
        Err(ProtocolError::InvalidSession(
            "expected one-octet parameter"
        ))
    );
    Ok(())
}

#[test]
fn reserved_bits_and_unknown_extensions_follow_annex_a_not_strict_rejection(
) -> Result<(), ProtocolError> {
    let input = [
        13, 14, 5, 6, 19, 1, 0xfe, 22, 1, 0x82, 20, 2, 0xe0, 2, 240, 0,
    ];
    assert_eq!(decode(&input)?, Spdu::Connect(Connection::duplex_v2(&[])));
    assert_eq!(decode(&[26, 3, 240, 1, 9])?, Spdu::AbortAccept);
    assert_eq!(decode(&[25, 3, 17, 1, 0xe3])?, decode(AB)?);
    assert_eq!(
        decode(&[26, 3, 18, 1, 0]),
        Err(ProtocolError::UnsupportedSession("T.62 parameter"))
    );
    assert_eq!(
        decode(&[26, 3, 17, 1, 1]),
        Err(ProtocolError::InvalidSession(
            "recognized parameter in wrong SPDU or group"
        ))
    );
    // Optional zero-LI values use their specified defaults: v1 and 0x0349, not v2/duplex.
    let Spdu::Connect(defaulted) = decode(&[13, 4, 5, 0, 20, 0])? else {
        return Err(ProtocolError::InvalidSession("test CN missing"));
    };
    assert_eq!(defaulted.versions, 1);
    assert_eq!(defaulted.requirements, 0x0349);
    Ok(())
}

#[test]
fn source_parameter_work_and_output_budgets_are_cumulative() -> Result<(), ProtocolError> {
    let mut source = DecodeBudget::new(Limits {
        max_input_bytes: CN.len(),
        ..Limits::default()
    })?;
    decode_tsdu(CN, &mut source)?;
    assert_eq!(
        decode_tsdu(CN, &mut source),
        Err(ProtocolError::LimitExceeded {
            resource: "session input bytes",
            limit: CN.len()
        })
    );
    let mut parameters = DecodeBudget::new(Limits {
        max_parameters: 3,
        ..Limits::default()
    })?;
    assert_eq!(
        decode_tsdu(CN, &mut parameters),
        Err(ProtocolError::LimitExceeded {
            resource: "session parameters",
            limit: 3
        })
    );
    let mut work = DecodeBudget::new(Limits {
        max_work: CN.len(),
        ..Limits::default()
    })?;
    assert_eq!(
        decode_tsdu(CN, &mut work),
        Err(ProtocolError::LimitExceeded {
            resource: "session decode work",
            limit: CN.len()
        })
    );
    assert_eq!(work.usage().input_bytes, CN.len());
    let mut output = EncodeBudget::new(EncodeLimits {
        max_output_bytes: CN.len(),
        ..EncodeLimits::default()
    })?;
    encode_tsdu(Spdu::Connect(Connection::duplex_v2(&[])), &mut output)?;
    assert_eq!(
        encode_tsdu(Spdu::AbortAccept, &mut output),
        Err(ProtocolError::LimitExceeded {
            resource: "session output bytes",
            limit: CN.len()
        })
    );
    let mut output_work = EncodeBudget::new(EncodeLimits {
        max_work: CN.len() * 8 - 1,
        ..EncodeLimits::default()
    })?;
    assert_eq!(
        encode_tsdu(Spdu::Connect(Connection::duplex_v2(&[])), &mut output_work),
        Err(ProtocolError::LimitExceeded {
            resource: "session encode work",
            limit: CN.len() * 8 - 1
        })
    );
    let mut small = DecodeBudget::new(Limits {
        max_tsdu_bytes: 4,
        ..Limits::default()
    })?;
    assert_eq!(
        decode_tsdu(&[1, 0, 1, 0, 7], &mut small),
        Err(ProtocolError::LimitExceeded {
            resource: "session TSDU bytes",
            limit: 4
        })
    );
    Ok(())
}

#[test]
fn control_spdu_maximum_is_checked_before_allocation() -> Result<(), ProtocolError> {
    let data = vec![1; 65519];
    let encoded = encode(Spdu::Accept(Connection::duplex_v2(&data)))?;
    assert_eq!(encoded.len(), 65539);
    assert_eq!(encoded[..4], [14, 255, 255, 255]);
    assert!(
        matches!(decode(&encoded)?, Spdu::Accept(value) if value.user_data.len() == data.len())
    );
    assert_eq!(
        encode(Spdu::Accept(Connection::duplex_v2(&vec![1; 65520]))),
        Err(ProtocolError::InvalidSession(
            "parameter body exceeds 65535 octets"
        ))
    );
    Ok(())
}

#[test]
fn abort_mandatory_reason_gates_and_refusal_codes_are_enforced() -> Result<(), ProtocolError> {
    assert_eq!(
        decode(&[25, 0]),
        Err(ProtocolError::InvalidSession(
            "AB lacks mandatory transport-disconnect parameter"
        ))
    );
    assert_eq!(
        decode(&[25, 6, 17, 1, 1, 193, 1, 7]),
        Err(ProtocolError::InvalidSession(
            "AB user data without user-abort flag"
        ))
    );
    assert_eq!(
        decode(&[25, 6, 17, 1, 1, 49, 1, 7]),
        Err(ProtocolError::InvalidSession(
            "AB reflection without protocol error"
        ))
    );
    assert_eq!(
        decode(&[12, 3, 50, 1, 128]),
        Err(ProtocolError::InvalidSession("reserved RF reason"))
    );
    assert_eq!(
        decode(&[12, 4, 50, 2, 0, 7]),
        Err(ProtocolError::InvalidSession(
            "RF data or requirements without reason 2"
        ))
    );
    let refusal = Refusal {
        user_reference: Some(&[1, 2]),
        common_reference: Some(&[3]),
        additional_reference: Some(&[4]),
        reason: 2,
        release_transport: true,
        versions: 2,
        requirements: Some(2),
        user_data: &[7, 8],
    };
    assert_eq!(
        decode(&encode(Spdu::Refuse(refusal))?)?,
        Spdu::Refuse(refusal)
    );
    Ok(())
}

#[test]
fn required_unsupported_features_are_refused_not_treated_as_extensions() -> Result<(), ProtocolError>
{
    for (mut offer, expected_reason) in [
        (Connection::duplex_v2(&[]), 134),
        (
            Connection {
                versions: 1,
                ..Connection::duplex_v2(&[])
            },
            132,
        ),
    ] {
        if expected_reason == 134 {
            offer.requirements = 0x82;
        }
        let wire = encode(Spdu::Connect(offer))?;
        let mut server = Session::new(Role::Responder, 50, 0)?;
        let result = receive(&mut server, 1, &wire)?;
        assert!(
            matches!(result.outgoing, Some(Spdu::Refuse(value)) if value.reason == expected_reason)
        );
        assert_eq!(server.state(), State::AwaitTransportClose);
        assert_eq!(server.next_deadline(), Some(51));
        assert!(!server.step(50, Input::Tick)?.close_transport);
        assert!(server.step(51, Input::Tick)?.close_transport);
    }
    // Advertising that the peer can receive extended concatenation does not require us to send it.
    let mut offer = Connection::duplex_v2(&[]);
    offer.extended_concatenation = true;
    let mut server = Session::new(Role::Responder, 50, 0)?;
    assert!(matches!(
        receive(&mut server, 1, &encode(Spdu::Connect(offer))?)?.indication,
        Some(Indication::ConnectRequested(_))
    ));
    let mut client = Session::new(Role::Initiator, 50, 0)?;
    assert!(matches!(
        client.step(1, Input::Connect(offer)),
        Err(ProtocolError::UnsupportedSession(_))
    ));
    assert_eq!(client.state(), State::TransportConnected);
    Ok(())
}

#[test]
fn negotiated_calling_selector_cannot_change_and_unexpected_dt_aborts() -> Result<(), ProtocolError>
{
    let mut client = Session::new(Role::Initiator, 50, 0)?;
    let mut offer = Connection::duplex_v2(&[]);
    offer.calling_selector = Some(&[1]);
    client.step(0, Input::Connect(offer))?;
    let mut reply = Connection::duplex_v2(&[]);
    reply.calling_selector = Some(&[2]);
    let encoded_reply = encode(Spdu::Accept(reply))?;
    let result = receive(&mut client, 1, &encoded_reply)?;
    assert!(matches!(result.outgoing, Some(Spdu::Abort(value)) if value.protocol_error));
    assert_eq!(client.state(), State::Aborting);
    let mut client = Session::new(Role::Initiator, 50, 0)?;
    client.step(0, Input::Connect(Connection::duplex_v2(&[])))?;
    let result = receive(&mut client, 1, &[1, 0, 1, 0, 7])?;
    assert_eq!(result.indication, Some(Indication::ProviderAborted));
    assert!(matches!(result.outgoing, Some(Spdu::Abort(_))));
    Ok(())
}

#[test]
fn normal_release_waits_for_peer_and_dn_sender_runs_tim() -> Result<(), ProtocolError> {
    let (mut caller, mut called) = connected()?;
    caller.step(4, Input::Release(&[]))?;
    assert_eq!(caller.state(), State::AwaitDisconnect);
    assert_eq!(
        receive(&mut caller, 5, &[1, 0, 1, 0, 7])?.indication,
        Some(Indication::Data(&[7]))
    );
    assert_eq!(
        receive(&mut called, 6, FN)?.indication,
        Some(Indication::ReleaseRequested(&[]))
    );
    assert!(called.can_respond_release());
    assert_eq!(
        called.step(7, Input::AcceptRelease(&[]))?.outgoing,
        Some(Spdu::Disconnect(&[]))
    );
    assert_eq!(called.state(), State::AwaitTransportClose);
    assert_eq!(called.next_deadline(), Some(107));
    let confirmed = receive(&mut caller, 8, DN)?;
    assert_eq!(
        confirmed.indication,
        Some(Indication::ReleaseConfirmed(&[]))
    );
    assert!(confirmed.close_transport);
    assert_eq!(called.step(9, Input::TransportClosed)?.indication, None);
    assert_eq!(called.next_deadline(), None);
    Ok(())
}

#[test]
fn fn_collision_obeys_original_transport_role_and_does_not_allow_late_data(
) -> Result<(), ProtocolError> {
    let (mut caller, mut called) = connected()?;
    caller.step(4, Input::Release(&[]))?;
    called.step(4, Input::Release(&[]))?;
    receive(&mut caller, 5, FN)?;
    receive(&mut called, 5, FN)?;
    assert!(caller.can_respond_release());
    assert!(!called.can_respond_release());
    assert_eq!(
        called.step(6, Input::AcceptRelease(&[])).err(),
        Some(ProtocolError::InvalidSessionState(
            "service request is not permitted in this state"
        ))
    );
    caller.step(6, Input::AcceptRelease(&[]))?;
    assert_eq!(caller.state(), State::AwaitCollisionDisconnect);
    assert_eq!(
        receive(&mut called, 7, DN)?.indication,
        Some(Indication::ReleaseConfirmed(&[]))
    );
    assert!(called.can_respond_release());
    called.step(8, Input::AcceptRelease(&[]))?;
    assert_eq!(called.state(), State::AwaitTransportClose);
    assert!(receive(&mut caller, 9, DN)?.close_transport);
    // A separate collision checks A.9 predicate p10 after the initiator's first DN.
    let (mut caller, mut called) = connected()?;
    caller.step(4, Input::Release(&[]))?;
    called.step(4, Input::Release(&[]))?;
    receive(&mut caller, 5, FN)?;
    caller.step(6, Input::AcceptRelease(&[]))?;
    assert_eq!(
        receive(&mut caller, 7, &[1, 0, 1, 0, 7])?.indication,
        Some(Indication::ProviderAborted)
    );
    assert_eq!(caller.state(), State::Aborting);
    Ok(())
}

#[test]
fn abort_ack_and_tim_are_real_terminal_boundaries() -> Result<(), ProtocolError> {
    let (mut caller, mut called) = connected()?;
    let abort = caller.step(4, Input::Abort(&[]))?;
    assert_eq!(abort.outgoing, Some(decode(AB)?));
    assert_eq!(caller.state(), State::Aborting);
    assert_eq!(caller.next_deadline(), Some(104));
    assert!(receive(&mut caller, 5, AC)?.outgoing.is_none());
    assert!(receive(&mut caller, 6, AA)?.close_transport);
    assert_eq!(caller.state(), State::Closed);
    let peer_abort = receive(&mut called, 7, AB)?;
    assert_eq!(peer_abort.indication, Some(Indication::UserAborted(&[])));
    assert!(peer_abort.close_transport);
    let (mut caller, _) = connected()?;
    caller.step(4, Input::Abort(&[]))?;
    assert!(!caller.step(103, Input::Tick)?.close_transport);
    assert!(caller.step(104, Input::Tick)?.close_transport);
    assert_eq!(caller.next_deadline(), None);
    Ok(())
}

#[test]
fn local_timeout_is_provider_abort_not_clean_release_and_time_cannot_wrap(
) -> Result<(), ProtocolError> {
    let mut session = Session::new(Role::Initiator, 10, 0)?;
    session.step(0, Input::Connect(Connection::duplex_v2(&[])))?;
    let result = receive(&mut session, 10, AC)?;
    assert_eq!(result.indication, Some(Indication::ProviderAborted));
    assert!(
        matches!(result.outgoing, Some(Spdu::Abort(abort)) if abort.unspecified && !abort.protocol_error)
    );
    assert_eq!(session.state(), State::Aborting);
    assert_eq!(session.next_deadline(), Some(20));
    assert_eq!(
        session.step(9, Input::Tick).err(),
        Some(ProtocolError::NonMonotonicTime)
    );
    assert_eq!(session.next_deadline(), Some(20));
    let mut session = Session::new(Role::Initiator, 10, u64::MAX - 5)?;
    assert_eq!(
        session
            .step(u64::MAX - 5, Input::Connect(Connection::duplex_v2(&[])))
            .err(),
        Some(ProtocolError::DeadlineOverflow)
    );
    assert_eq!(session.state(), State::TransportConnected);
    assert_eq!(session.next_deadline(), None);
    Ok(())
}

#[test]
fn malformed_wire_input_has_bounded_provider_abort_and_preserves_diagnostic(
) -> Result<(), ProtocolError> {
    let (mut caller, _) = connected()?;
    let result = receive(&mut caller, 4, &[1, 255, 0])?;
    assert_eq!(
        result.protocol_error,
        Some(ProtocolError::Truncated { offset: 2 })
    );
    assert_eq!(result.indication, Some(Indication::ProviderAborted));
    assert_eq!(caller.state(), State::Aborting);
    assert_eq!(caller.next_deadline(), Some(104));
    assert!(receive(&mut caller, 5, &[1, 255, 0])?.outgoing.is_none());
    assert!(caller.step(104, Input::Tick)?.close_transport);
    Ok(())
}

#[test]
fn optional_zero_li_nested_extensions_and_limits_do_not_change_protocol_meaning(
) -> Result<(), ProtocolError> {
    let token_setting_without_tokens = [13, 15, 5, 9, 19, 1, 0, 22, 1, 2, 26, 1, 0, 20, 2, 0, 2];
    assert_eq!(
        decode(&token_setting_without_tokens)?,
        Spdu::Connect(Connection::duplex_v2(&[]))
    );
    assert_eq!(
        decode(&[13, 4, 20, 2, 0, 0]),
        Err(ProtocolError::InvalidSession(
            "connection requires a valid duplex selection"
        ))
    );
    let nested = [13, 14, 5, 8, 19, 1, 0, 22, 1, 2, 240, 0, 20, 2, 0, 2];
    assert_eq!(decode(&nested)?, Spdu::Connect(Connection::duplex_v2(&[])));
    assert_eq!(decode(&[1, 0, 1, 2, 25, 0, 7])?, Spdu::Data(&[7]));
    let mut budget = DecodeBudget::new(Limits {
        max_parameters: 4,
        ..Limits::default()
    })?;
    assert_eq!(
        decode_tsdu(&nested, &mut budget),
        Err(ProtocolError::LimitExceeded {
            resource: "session parameters",
            limit: 4
        })
    );
    let (mut session, _) = connected()?;
    let mut budget = DecodeBudget::new(Limits {
        max_user_data_bytes: 1,
        ..Limits::default()
    })?;
    let limited = session.receive(4, &[1, 0, 1, 0, 7, 8], &mut budget)?;
    assert!(
        matches!(limited.outgoing, Some(Spdu::Abort(abort)) if abort.implementation_restriction && !abort.protocol_error)
    );
    assert_eq!(
        limited.protocol_error,
        Some(ProtocolError::LimitExceeded {
            resource: "session user data",
            limit: 1
        })
    );
    Ok(())
}

#[test]
fn rejected_local_encoding_leaves_session_unchanged_and_connect_response_is_bounded(
) -> Result<(), ProtocolError> {
    let mut session = Session::new(Role::Initiator, 100, 0)?;
    let oversized = vec![0; 10241];
    assert_eq!(
        session
            .step(0, Input::Connect(Connection::duplex_v2(&oversized)))
            .err(),
        Some(ProtocolError::LimitExceeded {
            resource: "CN extended user data",
            limit: 10240
        })
    );
    assert_eq!(session.state(), State::TransportConnected);
    assert_eq!(session.next_deadline(), None);
    let mut called = Session::new(Role::Responder, 100, 0)?;
    receive(&mut called, 1, CN)?;
    assert_eq!(called.next_deadline(), Some(101));
    assert_eq!(
        called.step(101, Input::Tick)?.indication,
        Some(Indication::ProviderAborted)
    );
    assert_eq!(called.state(), State::Aborting);
    Ok(())
}
