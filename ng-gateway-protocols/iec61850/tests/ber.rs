use ng_proto_iec61850::{
    ber::{
        BitString, Class, DecodeBudget, Element, EncodeLimits, LengthForm, Limits, Reader, Tag,
        Value, Writer,
    },
    error::ProtocolError,
};

const INTEGER: Tag = Tag::new(Class::Universal, false, 2);
const OCTETS: Tag = Tag::new(Class::Universal, false, 4);
const SEQUENCE: Tag = Tag::new(Class::Universal, true, 16);

fn decode(bytes: &[u8]) -> Result<Element<'_>, ProtocolError> {
    let mut budget = DecodeBudget::new(Limits::default())?;
    let mut reader = Reader::new(bytes, &mut budget)?;
    let element = reader
        .read()?
        .ok_or(ProtocolError::InvalidValue("test expected an element"))?;
    reader.finish()?;
    Ok(element)
}

#[test]
fn signed_128_bit_values_round_trip_without_narrowing() -> Result<(), ProtocolError> {
    for value in [
        i128::MIN,
        i128::MIN + 1,
        i128::from(i64::MIN) - 1,
        -129,
        -128,
        -1,
        0,
        127,
        128,
        i128::from(i64::MAX) + 1,
        i128::MAX,
    ] {
        let mut writer = Writer::new(EncodeLimits::default())?;
        writer.integer_i128(INTEGER, value)?;
        let encoded = writer.finish()?;
        assert_eq!(decode(&encoded)?.integer_i128()?, value);
    }
    assert_eq!(decode(&[2, 2, 0xff, 0x7f])?.integer_i128()?, -129);
    Ok(())
}

#[test]
fn positive_u64_requires_and_accepts_a_ninth_sign_octet() -> Result<(), ProtocolError> {
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.unsigned_u64(INTEGER, u64::MAX)?;
    let bytes = writer.finish()?;
    assert_eq!(
        bytes.as_ref(),
        &[2, 9, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
    );
    assert_eq!(decode(&bytes)?.unsigned_u64()?, u64::MAX);
    for value in [0, 127, 128, 255, 256, u32::MAX as u64, 1 << 63] {
        let mut writer = Writer::new(EncodeLimits::default())?;
        writer.unsigned_u64(INTEGER, value)?;
        assert_eq!(decode(&writer.finish()?)?.unsigned_u64()?, value);
    }
    assert_eq!(
        decode(&[2, 1, 0xff])?.unsigned_u64(),
        Err(ProtocolError::InvalidValue(
            "INTEGER exceeds u64 or is negative"
        ))
    );
    assert_eq!(
        decode(&[2, 2, 0, 1])?.integer_i128(),
        Err(ProtocolError::InvalidValue(
            "INTEGER has redundant sign octets"
        ))
    );
    assert_eq!(
        decode(&[2, 0])?.integer_i128(),
        Err(ProtocolError::InvalidValue("INTEGER is empty"))
    );
    Ok(())
}

#[test]
fn definite_and_indefinite_constructions_have_the_same_children() -> Result<(), ProtocolError> {
    for outer in [LengthForm::Definite, LengthForm::Indefinite] {
        for inner in [LengthForm::Definite, LengthForm::Indefinite] {
            let mut writer = Writer::new(EncodeLimits::default())?;
            writer.constructed(SEQUENCE, outer, |writer| {
                writer.constructed(SEQUENCE, inner, |writer| writer.integer_i128(INTEGER, 42))?;
                // EOC octets inside primitive contents must not close the parent.
                writer.primitive(OCTETS, &[0, 0, 7])
            })?;
            let encoded = writer.finish()?;
            let parsed = decode(&encoded)?;
            assert_eq!(parsed.encoded_len, encoded.len());
            let Value::Constructed(children) = parsed.value else {
                return Err(ProtocolError::InvalidValue("test expected a construction"));
            };
            assert_eq!(children.len(), 2);
            let Value::Constructed(grandchildren) = &children[0].value else {
                return Err(ProtocolError::InvalidValue(
                    "test expected a nested construction",
                ));
            };
            assert_eq!(grandchildren[0].integer_i128()?, 42);
            assert_eq!(children[1].primitive()?, &[0, 0, 7]);
        }
    }
    Ok(())
}

#[test]
fn enclosing_lengths_cannot_be_escaped_by_children() {
    assert_eq!(
        decode(&[0x30, 3, 4, 2, 0, 0]),
        Err(ProtocolError::Truncated { offset: 4 })
    );
    assert_eq!(
        decode(&[0x30, 4, 0x30, 0x80, 0, 0]),
        Ok(Element {
            tag: SEQUENCE,
            value: Value::Constructed(vec![Element {
                tag: SEQUENCE,
                value: Value::Constructed(vec![]),
                offset: 2,
                encoded_len: 4,
                indefinite: true
            }]),
            offset: 0,
            encoded_len: 6,
            indefinite: false,
        })
    );
    assert_eq!(
        decode(&[0x30, 2, 0x30, 0x80, 0, 0]),
        Err(ProtocolError::Truncated { offset: 4 })
    );
}

#[test]
fn malformed_length_and_end_markers_have_specific_errors() {
    let cases: &[(&[u8], ProtocolError)] = &[
        (&[4, 0x80, 0, 0], ProtocolError::InvalidLength { offset: 1 }),
        (&[4, 0xff], ProtocolError::InvalidLength { offset: 1 }),
        (&[4, 0x82, 0], ProtocolError::Truncated { offset: 3 }),
        (
            &[0, 0],
            ProtocolError::UnexpectedEndOfContents { offset: 0 },
        ),
        (
            &[0x30, 2, 0, 0],
            ProtocolError::UnexpectedEndOfContents { offset: 2 },
        ),
        (
            &[0x30, 0x80, 2, 1, 0],
            ProtocolError::Truncated { offset: 5 },
        ),
        (
            &[0x30, 0x80, 0, 1],
            ProtocolError::UnexpectedEndOfContents { offset: 2 },
        ),
    ];
    for (bytes, expected) in cases {
        assert_eq!(decode(bytes).as_ref().err(), Some(expected));
    }
}

#[test]
fn high_tags_are_bounded_and_round_trip() -> Result<(), ProtocolError> {
    for number in [30, 31, 127, 128, 16384, u32::MAX] {
        let tag = Tag::new(Class::Context, false, number);
        let mut writer = Writer::new(EncodeLimits::default())?;
        writer.primitive(tag, &[9])?;
        assert_eq!(decode(&writer.finish()?)?.tag, tag);
    }
    for bytes in [
        &[0x9f, 0x80, 31, 0][..],
        &[0x9f, 30, 0],
        &[0x9f, 0x90, 0x80, 0x80, 0x80, 0, 0],
    ] {
        assert_eq!(decode(bytes), Err(ProtocolError::InvalidTag { offset: 0 }));
    }
    Ok(())
}

#[test]
fn ber_accepts_nonminimal_lengths_but_not_redundant_integer_signs() -> Result<(), ProtocolError> {
    assert_eq!(decode(&[4, 0x83, 0, 0, 1, 42])?.primitive()?, &[42]);
    assert_eq!(
        decode(&[2, 2, 0xff, 0xff])?.integer_i128(),
        Err(ProtocolError::InvalidValue(
            "INTEGER has redundant sign octets"
        ))
    );
    Ok(())
}

#[test]
fn bit_strings_preserve_wire_order_and_ber_padding_semantics() -> Result<(), ProtocolError> {
    let bits = decode(&[3, 2, 6, 0xbf])?.bit_string()?;
    assert_eq!(bits.len(), 2);
    assert_eq!(
        (bits.bit(0), bits.bit(1), bits.bit(2)),
        (Some(true), Some(false), None)
    );
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.bit_string(Tag::new(Class::Universal, false, 3), bits)?;
    assert_eq!(writer.finish()?.as_ref(), &[3, 2, 6, 0x80]);
    assert_eq!(
        BitString::new(1, &[]),
        Err(ProtocolError::InvalidValue(
            "invalid BIT STRING unused-bit count"
        ))
    );
    assert_eq!(
        BitString::new(8, &[0]),
        Err(ProtocolError::InvalidValue(
            "invalid BIT STRING unused-bit count"
        ))
    );
    assert!(BitString::new(0, &[])?.is_empty());
    Ok(())
}

#[test]
fn source_bytes_and_nodes_are_cumulative_across_readers() -> Result<(), ProtocolError> {
    let mut budget = DecodeBudget::new(Limits {
        max_nodes: 2,
        max_input_bytes: 9,
        ..Limits::default()
    })?;
    for _ in 0..2 {
        let mut reader = Reader::new(&[2, 1, 1], &mut budget)?;
        assert_eq!(
            reader
                .read()?
                .ok_or(ProtocolError::InvalidValue("missing test value"))?
                .integer_i128()?,
            1
        );
        reader.finish()?;
    }
    let mut reader = Reader::new(&[2, 1, 1], &mut budget)?;
    assert_eq!(
        reader.read(),
        Err(ProtocolError::LimitExceeded {
            resource: "BER nodes",
            limit: 2
        })
    );
    assert_eq!(reader.read(), Err(ProtocolError::Poisoned));
    assert_eq!(reader.finish(), Err(ProtocolError::Poisoned));
    assert_eq!(budget.usage().input_bytes, 9);
    assert!(matches!(
        Reader::new(&[2, 0], &mut budget),
        Err(ProtocolError::LimitExceeded {
            resource: "BER input bytes",
            limit: 9
        })
    ));
    Ok(())
}

#[test]
fn work_depth_and_allocation_limits_apply_inside_constructions() -> Result<(), ProtocolError> {
    for (limits, bytes, expected) in [
        (
            Limits {
                max_depth: 2,
                ..Limits::default()
            },
            &[0x30, 4, 0x30, 2, 4, 0][..],
            ProtocolError::LimitExceeded {
                resource: "BER depth",
                limit: 2,
            },
        ),
        (
            Limits {
                max_allocation_bytes: 0,
                ..Limits::default()
            },
            &[0x30, 2, 4, 0],
            ProtocolError::LimitExceeded {
                resource: "BER allocation bytes",
                limit: 0,
            },
        ),
        (
            Limits {
                max_work: 4,
                ..Limits::default()
            },
            &[4, 3, 1, 2, 3],
            ProtocolError::LimitExceeded {
                resource: "BER work",
                limit: 4,
            },
        ),
    ] {
        let mut budget = DecodeBudget::new(limits)?;
        assert_eq!(Reader::new(bytes, &mut budget)?.read(), Err(expected));
    }
    assert!(matches!(
        DecodeBudget::new(Limits {
            max_depth: 65,
            ..Limits::default()
        }),
        Err(ProtocolError::InvalidConfiguration(_))
    ));
    Ok(())
}

#[test]
fn child_array_growth_is_charged_to_the_work_budget() -> Result<(), ProtocolError> {
    let bytes = [0x30, 10, 4, 0, 4, 0, 4, 0, 4, 0, 4, 0];
    let mut budget = DecodeBudget::new(Limits {
        max_work: 12,
        ..Limits::default()
    })?;
    assert_eq!(
        Reader::new(&bytes, &mut budget)?.read(),
        Err(ProtocolError::LimitExceeded {
            resource: "BER work",
            limit: 12
        })
    );
    Ok(())
}

#[test]
fn failed_encoding_cannot_release_a_partial_pdu() -> Result<(), ProtocolError> {
    let mut writer = Writer::new(EncodeLimits {
        max_output_bytes: 3,
        ..EncodeLimits::default()
    })?;
    assert_eq!(
        writer.primitive(OCTETS, &[1, 2]),
        Err(ProtocolError::LimitExceeded {
            resource: "BER output bytes",
            limit: 3
        })
    );
    assert_eq!(writer.finish(), Err(ProtocolError::Poisoned));
    let mut writer = Writer::new(EncodeLimits {
        max_nodes: 1,
        ..EncodeLimits::default()
    })?;
    assert_eq!(
        writer.constructed(SEQUENCE, LengthForm::Definite, |writer| {
            let _ = writer.boolean(Tag::new(Class::Context, false, 1), true);
            Ok(())
        }),
        Err(ProtocolError::Poisoned)
    );
    assert_eq!(writer.finish(), Err(ProtocolError::Poisoned));
    Ok(())
}

#[test]
fn long_constructed_lengths_patch_without_corrupting_contents() -> Result<(), ProtocolError> {
    for size in [127, 128, 255, 256, 65535] {
        let value = vec![0xa5; size];
        let mut writer = Writer::new(EncodeLimits::default())?;
        writer.constructed(SEQUENCE, LengthForm::Definite, |writer| {
            writer.primitive(OCTETS, &value)
        })?;
        let encoded = writer.finish()?;
        let Value::Constructed(children) = decode(&encoded)?.value else {
            return Err(ProtocolError::InvalidValue("test expected construction"));
        };
        assert_eq!(children[0].primitive()?, value.as_slice());
    }
    Ok(())
}

#[test]
fn every_truncated_prefix_is_rejected_and_trailing_bytes_are_not_ignored(
) -> Result<(), ProtocolError> {
    let input = [0x30, 0x80, 0x9f, 0x41, 3, 1, 2, 3, 0, 0];
    for length in 1..input.len() {
        let error = decode(&input[..length]);
        assert!(
            matches!(error, Err(ProtocolError::Truncated { .. })),
            "prefix {length}: {error:?}"
        );
    }
    assert_eq!(
        decode(&[4, 0, 4, 0]),
        Err(ProtocolError::TrailingData { offset: 2 })
    );
    decode(&input)?;
    Ok(())
}
