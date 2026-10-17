use bytes::Bytes;
use ng_proto_iec61850::{
    error::ProtocolError,
    transport::{
        Connect, Reassembler, Tpdu, TpduSize, TpktDecoder, TransportLimits, DEFAULT_TPDU_BYTES,
        MAX_TPKT_BYTES,
    },
};

#[test]
fn absent_c0_has_rfc1006_default_and_cc_cannot_increase_the_offer() -> Result<(), ProtocolError> {
    let raw = Bytes::from_static(&[6, 0xd0, 0, 7, 0, 9, 0]);
    let Tpdu::ConnectionConfirm(confirm) = Tpdu::decode(raw)? else {
        return Err(ProtocolError::InvalidValue("test expected CC"));
    };
    assert_eq!(confirm.tpdu_size, TpduSize::Default);
    assert_eq!(confirm.tpdu_size.bytes()?, DEFAULT_TPDU_BYTES);
    assert_eq!(confirm.tpdu_size.max_payload()?, 65528);
    let request = Connect {
        source_reference: 7,
        ..Connect::default()
    };
    confirm.validate_confirmation(&request)?;
    assert_eq!(
        confirm.validate_confirmation(&Connect {
            tpdu_size: TpduSize::Explicit(10),
            ..request.clone()
        }),
        Err(ProtocolError::InvalidTransport(
            "CC increases the proposed TPDU size"
        ))
    );
    assert_eq!(
        confirm.validate_confirmation(&Connect {
            source_reference: 8,
            ..request
        }),
        Err(ProtocolError::InvalidTransport(
            "CC destination reference does not match CR"
        ))
    );
    assert_eq!(
        TpduSize::Default.negotiate(TpduSize::Explicit(13))?,
        TpduSize::Explicit(13)
    );
    Ok(())
}

#[test]
fn control_parameter_lengths_duplicates_and_class_are_checked() {
    let cases: &[(&[u8], &str)] = &[
        (
            &[8, 0xd0, 0, 1, 0, 2, 0, 0xc0, 0],
            "C0 parameter must have one octet",
        ),
        (
            &[10, 0xd0, 0, 1, 0, 2, 0, 0xc0, 2, 10, 0],
            "C0 parameter must have one octet",
        ),
        (
            &[12, 0xd0, 0, 1, 0, 2, 0, 0xc0, 1, 10, 0xc0, 1, 10],
            "duplicate COTP parameter",
        ),
        (
            &[6, 0xd0, 0, 1, 0, 2, 0x10],
            "only class 0 without transport options is supported",
        ),
        (
            &[6, 0xe0, 0, 1, 0, 2, 0],
            "CR destination reference must be zero",
        ),
        (
            &[8, 0xd0, 0, 1, 0, 2, 0, 0xc1, 3],
            "COTP parameter exceeds header",
        ),
        (
            &[7, 0xd0, 0, 1, 0, 2, 0, 0xc1],
            "COTP parameter length is missing",
        ),
        (
            &[9, 0xd0, 0, 1, 0, 2, 0, 0xc0, 1, 6],
            "C0 TPDU-size exponent is outside 7..13",
        ),
    ];
    for (bytes, expected) in cases {
        let actual = Tpdu::decode(Bytes::copy_from_slice(bytes));
        assert!(
            matches!(actual, Err(ProtocolError::InvalidTransport(reason)) if reason == *expected),
            "{actual:?}"
        );
    }
}

#[test]
fn selectors_are_opaque_and_connections_round_trip() -> Result<(), ProtocolError> {
    let request = Tpdu::ConnectionRequest(Connect {
        source_reference: 0x1234,
        tpdu_size: TpduSize::Explicit(10),
        calling_selector: Some(Bytes::from_static(&[0, 1, 2, 0xff])),
        called_selector: Some(Bytes::new()),
        ..Connect::default()
    });
    let packet = request.encode_tpkt(TpduSize::Default)?;
    let mut decoder = TpktDecoder::new(256, TpduSize::Default)?;
    decoder.push(&packet)?;
    let raw = decoder
        .next_packet()?
        .ok_or(ProtocolError::InvalidValue("test expected packet"))?;
    assert_eq!(Tpdu::decode(raw)?, request);
    Ok(())
}

#[test]
fn every_tcp_split_and_coalesced_packets_are_handled() -> Result<(), ProtocolError> {
    let message = Tpdu::Data {
        end_of_tsdu: true,
        payload: Bytes::from_static(&[1, 2, 3]),
    };
    let packet = message.encode_tpkt(TpduSize::Default)?;
    for split in 0..packet.len() {
        let mut decoder = TpktDecoder::new(64, TpduSize::Default)?;
        decoder.push(&packet[..split])?;
        assert_eq!(decoder.next_packet()?, None);
        decoder.push(&packet[split..])?;
        assert_eq!(
            Tpdu::decode(
                decoder
                    .next_packet()?
                    .ok_or(ProtocolError::InvalidValue("test expected packet"))?
            )?,
            message
        );
        assert_eq!(decoder.next_packet()?, None);
    }
    let mut decoder = TpktDecoder::new(64, TpduSize::Default)?;
    decoder.push(&packet)?;
    decoder.push(&packet)?;
    for _ in 0..2 {
        assert_eq!(
            Tpdu::decode(
                decoder
                    .next_packet()?
                    .ok_or(ProtocolError::InvalidValue("test expected packet"))?
            )?,
            message
        );
    }
    assert_eq!(decoder.buffered_bytes(), 0);
    Ok(())
}

#[test]
fn maximum_rfc1006_frame_fits_and_one_more_octet_is_refused() -> Result<(), ProtocolError> {
    let packet = Tpdu::Data {
        end_of_tsdu: true,
        payload: Bytes::from(vec![0; 65528]),
    }
    .encode_tpkt(TpduSize::Default)?;
    assert_eq!(packet.len(), MAX_TPKT_BYTES);
    let mut decoder = TpktDecoder::new(MAX_TPKT_BYTES, TpduSize::Default)?;
    decoder.push(&packet)?;
    assert_eq!(
        decoder
            .next_packet()?
            .ok_or(ProtocolError::InvalidValue("test expected packet"))?
            .len(),
        DEFAULT_TPDU_BYTES
    );
    assert_eq!(
        Tpdu::Data {
            end_of_tsdu: true,
            payload: Bytes::from(vec![0; 65529])
        }
        .encode_tpkt(TpduSize::Default),
        Err(ProtocolError::LimitExceeded {
            resource: "TPDU bytes",
            limit: 65531
        })
    );
    Ok(())
}

#[test]
fn announced_frame_limits_are_checked_before_waiting_for_the_body() -> Result<(), ProtocolError> {
    let mut decoder = TpktDecoder::new(16, TpduSize::Default)?;
    decoder.push(&[3, 0, 0, 17])?;
    assert_eq!(
        decoder.next_packet(),
        Err(ProtocolError::LimitExceeded {
            resource: "TPKT buffered bytes",
            limit: 16
        })
    );
    assert_eq!(decoder.push(&[0]), Err(ProtocolError::Poisoned));
    let mut decoder = TpktDecoder::new(256, TpduSize::Explicit(7))?;
    decoder.push(&[3, 0, 0, 133])?;
    assert_eq!(
        decoder.next_packet(),
        Err(ProtocolError::LimitExceeded {
            resource: "TPDU bytes",
            limit: 128
        })
    );
    Ok(())
}

#[test]
fn aggregate_socket_buffer_is_bounded_and_malformed_framing_is_terminal(
) -> Result<(), ProtocolError> {
    let mut decoder = TpktDecoder::new(7, TpduSize::Default)?;
    assert_eq!(
        decoder.push(&[0; 8]),
        Err(ProtocolError::LimitExceeded {
            resource: "TPKT buffered bytes",
            limit: 7
        })
    );
    assert_eq!(decoder.buffered_bytes(), 0);
    for input in [[2, 0, 0, 7], [3, 0, 0, 6]] {
        let mut decoder = TpktDecoder::new(7, TpduSize::Default)?;
        decoder.push(&input)?;
        assert!(matches!(
            decoder.next_packet(),
            Err(ProtocolError::InvalidTransport(_))
        ));
        assert_eq!(decoder.next_packet(), Err(ProtocolError::Poisoned));
    }
    Ok(())
}

#[test]
fn class_zero_dt_checks_header_length_and_ignores_reserved_low_bits() -> Result<(), ProtocolError> {
    assert_eq!(
        Tpdu::decode(Bytes::from_static(&[3, 0xf0, 0x80, 0])),
        Err(ProtocolError::InvalidTransport(
            "class-0 DT header must have length 2"
        ))
    );
    assert_eq!(
        Tpdu::decode(Bytes::from_static(&[2, 0xf0, 0xff, 42]))?,
        Tpdu::Data {
            end_of_tsdu: true,
            payload: Bytes::from_static(&[42])
        }
    );
    assert_eq!(
        Tpdu::decode(Bytes::from_static(&[1, 0x10])),
        Err(ProtocolError::UnsupportedTpdu(0x10))
    );
    Ok(())
}

#[test]
fn single_and_multi_segment_tsdu_share_the_same_byte_limit() -> Result<(), ProtocolError> {
    let limits = TransportLimits {
        max_tsdu_bytes: 3,
        max_segments: 3,
    };
    let mut single = Reassembler::new(limits)?;
    assert_eq!(
        single.push(true, Bytes::from_static(&[1, 2, 3, 4])),
        Err(ProtocolError::LimitExceeded {
            resource: "TSDU bytes",
            limit: 3
        })
    );
    let mut multi = Reassembler::new(limits)?;
    assert_eq!(multi.push(false, Bytes::from_static(&[1, 2]))?, None);
    assert_eq!(
        multi.push(true, Bytes::from_static(&[3, 4])),
        Err(ProtocolError::LimitExceeded {
            resource: "TSDU bytes",
            limit: 3
        })
    );
    assert_eq!(multi.push(true, Bytes::new()), Err(ProtocolError::Poisoned));
    Ok(())
}

#[test]
fn completed_reassembly_cannot_leak_into_the_next_tsdu() -> Result<(), ProtocolError> {
    let mut assembler = Reassembler::new(TransportLimits {
        max_tsdu_bytes: 8,
        max_segments: 3,
    })?;
    assert_eq!(assembler.push(false, Bytes::from_static(&[1, 2]))?, None);
    assert!(assembler.is_pending());
    assert_eq!(
        assembler.push(true, Bytes::from_static(&[3]))?,
        Some(Bytes::from_static(&[1, 2, 3]))
    );
    assert!(!assembler.is_pending());
    assert_eq!(assembler.buffered_bytes(), 0);
    assert_eq!(
        assembler.push(true, Bytes::from_static(&[4]))?,
        Some(Bytes::from_static(&[4]))
    );
    Ok(())
}

#[test]
fn empty_segments_consume_quota_and_discard_is_terminal() -> Result<(), ProtocolError> {
    let mut assembler = Reassembler::new(TransportLimits {
        max_tsdu_bytes: 8,
        max_segments: 2,
    })?;
    assert_eq!(assembler.push(false, Bytes::new())?, None);
    assert!(assembler.is_pending());
    assert_eq!(assembler.push(false, Bytes::new())?, None);
    assert_eq!(
        assembler.push(true, Bytes::new()),
        Err(ProtocolError::LimitExceeded {
            resource: "TSDU segments",
            limit: 2
        })
    );
    let mut assembler = Reassembler::new(TransportLimits::default())?;
    assembler.push(false, Bytes::from_static(&[1, 2]))?;
    assembler.discard();
    assert!(!assembler.is_pending());
    assert_eq!(assembler.buffered_bytes(), 0);
    assert_eq!(
        assembler.push(true, Bytes::from_static(&[3])),
        Err(ProtocolError::Poisoned)
    );
    Ok(())
}
