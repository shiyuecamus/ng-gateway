use ng_proto_iec104::asdu::{
    Address, Cause, Error, Identifier, Transmission, TypeId, VariableStructure, IDENTIFIER_BYTES,
};

/// IEC104 Figure31 requires one QueryLog object and SQ=0, even though its body has a fixed width.
#[test]
fn query_log_cannot_be_reinterpreted_as_multiple_or_sequence_objects() -> Result<(), Error> {
    let mut id = Identifier::try_from([127, 1, 13, 9, 0x34, 0x12].as_slice())?;
    id.validate_payload(&[0; 19])?;
    id.variable = VariableStructure::try_from((true, 1))?;
    assert_eq!(id.validate_payload(&[0; 19]), Err(Error::Payload));
    id.variable = VariableStructure::try_from((false, 2))?;
    assert_eq!(id.validate_payload(&[0; 38]), Err(Error::Payload));
    Ok(())
}

/// A segment's LOS is an exact byte bound, independent of the complete three-byte address.
#[test]
fn file_segment_los_controls_the_complete_payload_admission() -> Result<(), Error> {
    let mut id = Identifier::try_from([125, 1, 13, 9, 0x34, 0x12].as_slice())?;
    for length in [0usize, 1, 7, 236] {
        let mut payload = vec![7, 0, 1, 0x34, 0x12, 0xab, length as u8];
        payload.extend((0..length).map(|v| v as u8));
        id.validate_payload(&payload)?;
        assert_eq!(
            id.validate_payload(&payload[..payload.len() - 1]),
            Err(Error::Payload)
        );
        payload.push(0);
        assert_eq!(id.validate_payload(&payload), Err(Error::Payload));
    }
    id.variable = VariableStructure::try_from((true, 1))?;
    assert_eq!(id.validate_payload(&[0; 7]), Err(Error::Payload));
    id.variable = VariableStructure::try_from((false, 2))?;
    assert_eq!(id.validate_payload(&[0; 14]), Err(Error::Payload));
    Ok(())
}

/// Test and negative flags never become a positive application acknowledgement or a reserved cause.
#[test]
fn identifier_cause_bits_and_count_keep_independent_exact_meanings() -> Result<(), Error> {
    for octet in 0..=u8::MAX {
        let vsq = VariableStructure::from(octet);
        assert_eq!(vsq.count(), usize::from(octet % 128));
        assert_eq!(vsq.sequence(), octet >= 128);
        assert_eq!(u8::from(vsq), octet);
        assert_eq!(
            VariableStructure::try_from((octet >= 128, usize::from(octet % 128)))?,
            vsq
        );

        let cause = octet & 0x3f;
        if matches!(cause, 1..=16 | 20..=41 | 44..=47) {
            let transmission = Transmission::try_from(octet)?;
            assert_eq!(transmission.test, octet & 0x80 != 0);
            assert_eq!(transmission.negative, octet & 0x40 != 0);
            assert_eq!(u8::from(transmission), octet);
        } else {
            assert_eq!(Cause::try_from(cause), Err(Error::Cause(cause)));
            assert_eq!(
                Transmission::try_from(octet),
                Err(Error::Transmission(octet))
            );
            let header = [1, 1, octet, 9, 0x34, 0x12];
            assert_eq!(
                Identifier::try_from(header.as_slice()),
                Err(Error::IdentifierTransmission(header))
            );
        }
    }
    assert_eq!(
        VariableStructure::try_from((true, 128)),
        Err(Error::Count(128))
    );
    let bytes = [1, 0x82, 0xc3, 9, 0x34, 0x12];
    let identifier = Identifier::try_from(bytes.as_slice())?;
    assert!(identifier.transmission.test && identifier.transmission.negative);
    assert_eq!(identifier.transmission.cause, Cause::Spontaneous);
    assert_eq!(identifier.variable.count(), 2);
    assert_eq!(identifier.originator, 9);
    assert_eq!(identifier.common_address, 0x1234);
    assert_eq!(<[u8; IDENTIFIER_BYTES]>::from(identifier), bytes);
    Ok(())
}

/// A rejected COT must retain the original flag octet and its address context.
#[test]
fn unknown_cot_error_keeps_the_wire_identifier() {
    let raw = [1, 1, 0xd3, 9, 0x34, 0x12];
    let error = Identifier::try_from(raw.as_slice()).expect_err("reserved cause is inadmissible");
    assert_eq!(error, Error::IdentifierTransmission(raw));
    assert!(error.to_string().contains("D3"), "{error}");
}

/// Complete fixed layouts deny count/length substitution and prove the last inferred SQ address.
#[test]
fn fixed_payload_shapes_and_explicit_sequence_admission_fail_before_output() -> Result<(), Error> {
    let mut identifier = Identifier::try_from([1, 2, 3, 0, 1, 0].as_slice())?;
    identifier.validate_payload(&[7, 0, 0, 0, 7, 0, 1, 1])?;
    assert_eq!(
        identifier.validate_payload(&[7, 0, 0, 1]),
        Err(Error::Payload)
    );
    assert_eq!(
        identifier.validate_payload(&[7, 0, 0, 0, 7, 0, 1, 1, 0]),
        Err(Error::Payload)
    );
    identifier.variable = VariableStructure::try_from((true, 2))?;
    identifier.validate_payload(&[0xff, 0xff, 0, 0, 1])?;
    assert_eq!(
        identifier.validate_payload(&[0xff, 0xff, 0xff, 0, 1]),
        Err(Error::Address(0x01000000))
    );
    assert_eq!(
        identifier
            .variable
            .validate_addresses([Address::from([1, 0, 0]), Address::from([3, 0, 0])].into_iter()),
        Err(Error::SequenceAddress)
    );
    identifier.type_id = TypeId::C_SC_NA_1;
    assert_eq!(
        identifier.validate_payload(&[1, 0, 0, 0, 1]),
        Err(Error::Payload)
    );
    identifier.type_id = TypeId::S_CH_NA_1;
    assert_eq!(
        identifier.validate_payload(&[1, 0, 0, 0, 1]),
        Err(Error::Layout(TypeId::S_CH_NA_1))
    );
    Ok(())
}

/// Every admitted fixed format rejects both truncated and trailing octets; unsupported layouts stay explicit.
#[test]
fn complete_fixed_layout_catalogue_bounds_every_supported_type() -> Result<(), Error> {
    let mut fixed = 0;
    for octet in 0..=u8::MAX {
        let Ok(type_id) = TypeId::try_from(octet) else {
            continue;
        };
        let identifier = Identifier {
            type_id,
            variable: VariableStructure::try_from((false, 1))?,
            transmission: Transmission {
                test: false,
                negative: false,
                cause: Cause::Spontaneous,
            },
            originator: 0,
            common_address: 1,
        };
        let Some(width) = type_id.element_bytes() else {
            if type_id == TypeId::F_SG_NA_1 {
                identifier.validate_payload(&[0; 7])?;
                assert_eq!(identifier.validate_payload(&[0; 6]), Err(Error::Payload));
                assert_eq!(identifier.validate_payload(&[0; 8]), Err(Error::Payload));
                continue;
            }
            assert_eq!(
                identifier.validate_payload(&[0, 0, 0]),
                Err(Error::Layout(type_id))
            );
            continue;
        };
        fixed += 1;
        let body = vec![0; 3 + width];
        identifier.validate_payload(&body)?;
        assert_eq!(
            identifier.validate_payload(&body[..body.len() - 1]),
            Err(Error::Payload)
        );
        let mut trailing = body.clone();
        trailing.push(0);
        assert_eq!(identifier.validate_payload(&trailing), Err(Error::Payload));
        if type_id.single_object() {
            let mut invalid = identifier;
            invalid.variable = VariableStructure::try_from((false, 2))?;
            assert_eq!(invalid.validate_payload(&[0; 3]), Err(Error::Payload));
        }
    }
    assert_eq!(fixed, 67);
    Ok(())
}

/// All octets participate in identity and SQ cannot wrap at the protocol boundary.
#[test]
fn address_octets_and_sequence_preserve_complete24bit_identity() -> Result<(), Error> {
    for (value, bytes) in [
        (0, [0, 0, 0]),
        (7, [7, 0, 0]),
        (0xffff, [0xff, 0xff, 0]),
        (0x010007, [7, 0, 1]),
        (0x010000, [0, 0, 1]),
        (0xffffff, [0xff, 0xff, 0xff]),
    ] {
        let address = Address::try_from(value)?;
        assert_eq!(<[u8; 3]>::from(address), bytes);
        assert_eq!(u32::from(Address::from(bytes)), value);
    }
    for (address, bytes) in [
        (0, [0, 0]),
        (0x1234, [0x34, 0x12]),
        (0xfffe, [0xfe, 0xff]),
        (0xffff, [0xff, 0xff]),
    ] {
        let raw = [1, 1, 3, 9, bytes[0], bytes[1]];
        let identifier = Identifier::try_from(raw.as_slice())?;
        assert_eq!(identifier.common_address, address);
        assert_eq!(<[u8; IDENTIFIER_BYTES]>::from(identifier), raw);
    }
    assert_ne!(Address::from([7, 0, 0]), Address::from([7, 0, 1]));
    assert_eq!(u32::from(Address::try_from(0xffff)?.next()?), 0x010000);
    assert_eq!(Address::MAX.next(), Err(Error::Address(0x01000000)));
    assert_eq!(
        Address::try_from(0x01000000),
        Err(Error::Address(0x01000000))
    );
    Ok(())
}

/// Assignments independently cross-checked against pinned lib60870's public TypeID table.
#[test]
fn every_wire_identity_preserves_its_exact_octet_and_reserved_values_fail_closed(
) -> Result<(), Error> {
    for octet in 0..=u8::MAX {
        let assigned = matches!(octet, 1..=21 | 30..=41 | 45..=51 | 58..=64 | 70
            | 81..=87 | 90..=95 | 100..=107 | 110..=113 | 120..=127);
        match TypeId::try_from(octet) {
            Ok(value) => {
                assert!(assigned, "reserved octet {octet} was accepted");
                assert_eq!(
                    u8::from(value),
                    octet,
                    "an identity must never become another type"
                );
            }
            Err(error) => {
                assert!(!assigned, "assigned octet {octet} was rejected");
                assert_eq!(error, Error::TypeId(octet));
            }
        }
    }
    assert_eq!(TypeId::try_from(16)?, TypeId::M_IT_TA_1);
    for reserved in 52..=57 {
        assert_eq!(TypeId::try_from(reserved), Err(Error::TypeId(reserved)));
    }
    Ok(())
}
