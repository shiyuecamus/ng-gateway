use ng_proto_iec104::{
    asdu::{
        Address, Cause, Error as AsduError, Identifier, Transmission, TypeId, VariableStructure,
        IDENTIFIER_BYTES,
    },
    information::{
        CounterReading, DoublePoint, DoubleState, OutputCircuits, ProtectionEvent,
        ProtectionQuality, QualityDescriptor, QualityFlags, SinglePoint, StartEvents, StepPosition,
    },
    monitoring::{Encoding, Error, Message, Object, Value},
    time::{Elapsed, Full, Partial, Source},
};
use std::error::Error as StdError;

type Case = (TypeId, Vec<u8>, Value, Option<Source>);

/// Literal layouts are cross-checked by the pinned lib60870 public constructors in the TCP fixture.
fn cases() -> Result<Vec<Case>, Box<dyn StdError>> {
    let qds = QualityDescriptor::from(0xf1);
    let partial = Source::Partial(Partial::from([0xd2, 4, 0xd2]));
    let full = Source::Full(Full::from([0xd2, 4, 0xd2, 0x83, 0xa5, 6, 26]));
    let families = [
        (
            [1, 2, 30],
            vec![0xf1],
            Value::Single(SinglePoint::from(0xf1)),
        ),
        (
            [3, 4, 31],
            vec![0xf2],
            Value::Double(DoublePoint::from(0xf2)),
        ),
        (
            [5, 6, 32],
            vec![0xff, 0xf1],
            Value::Step {
                position: StepPosition::new(-1, true)?,
                quality: qds,
            },
        ),
        (
            [7, 8, 33],
            vec![0xef, 0xcd, 0xab, 0x89, 0xf1],
            Value::Bitstring {
                bits: 0x89abcdef,
                quality: qds,
            },
        ),
        (
            [9, 10, 34],
            vec![0, 0x80, 0xf1],
            Value::Normalized {
                value: i16::MIN.into(),
                quality: Some(qds),
            },
        ),
        (
            [11, 12, 35],
            vec![0xc7, 0xcf, 0xf1],
            Value::Scaled {
                value: -12345,
                quality: qds,
            },
        ),
        (
            [13, 14, 36],
            vec![0, 0, 0x20, 0xc0, 0xf1],
            Value::ShortFloat {
                bits: (-2.5f32).to_bits(),
                quality: qds,
            },
        ),
        (
            [15, 16, 37],
            vec![0, 0, 0, 0x80, 0xe3],
            Value::Integrated(CounterReading::new(i32::MIN, 3, true, true, true)?),
        ),
    ];
    let mut cases = Vec::new();
    for (types, bytes, value) in families {
        for (type_id, time) in types.into_iter().zip([None, Some(partial), Some(full)]) {
            let mut element = bytes.clone();
            match time {
                None => {}
                Some(Source::Partial(time)) => element.extend(<[u8; 3]>::from(time)),
                Some(Source::Full(time)) => element.extend(<[u8; 7]>::from(time)),
            }
            cases.push((TypeId::try_from(type_id)?, element, value, time));
        }
    }
    for (types, bytes, value) in [
        (
            [17, 38],
            vec![0x3a, 0xd2, 4],
            Value::ProtectionSingle {
                event: ProtectionEvent::from(0x3a),
                elapsed: Elapsed::from(1234),
            },
        ),
        (
            [18, 39],
            vec![0x25, 0x38, 0xd2, 4],
            Value::ProtectionStart {
                events: StartEvents::from(0x25),
                quality: ProtectionQuality::from(0x38),
                elapsed: Elapsed::from(1234),
            },
        ),
        (
            [19, 40],
            vec![9, 0x38, 0xd2, 4],
            Value::ProtectionOutput {
                circuits: OutputCircuits::from(9),
                quality: ProtectionQuality::from(0x38),
                elapsed: Elapsed::from(1234),
            },
        ),
    ] {
        for (type_id, time) in types.into_iter().zip([partial, full]) {
            let mut element = bytes.clone();
            match time {
                Source::Partial(time) => element.extend(<[u8; 3]>::from(time)),
                Source::Full(time) => element.extend(<[u8; 7]>::from(time)),
            }
            cases.push((TypeId::try_from(type_id)?, element, value, Some(time)));
        }
    }
    cases.push((
        TypeId::M_PS_NA_1,
        vec![0x5a, 0xa5, 0xa5, 0x5a, 0xf1],
        Value::PackedStatus {
            status: 0xa55a,
            changed: 0x5aa5,
            quality: qds,
        },
        None,
    ));
    cases.push((
        TypeId::M_ME_ND_1,
        vec![0, 0x80],
        Value::Normalized {
            value: i16::MIN.into(),
            quality: None,
        },
        None,
    ));
    Ok(cases)
}

fn identifier(
    type_id: TypeId,
    sequence: bool,
    count: usize,
) -> Result<Identifier, Box<dyn StdError>> {
    Ok(Identifier {
        type_id,
        variable: VariableStructure::try_from((sequence, count))?,
        transmission: Transmission {
            test: true,
            negative: false,
            cause: Cause::Spontaneous,
        },
        originator: 9,
        common_address: 0x1234,
    })
}

/// Golden SQ/non-SQ objects preserve every field and exact type/time association without allocation.
#[test]
fn all32_monitoring_formats_preserve_literal_fields_and_exact_encoding(
) -> Result<(), Box<dyn StdError>> {
    let cases = cases()?;
    assert_eq!(cases.len(), 32);
    for (type_id, element, value, time) in cases {
        for sequence in [false, true] {
            let id = identifier(type_id, sequence, 2)?;
            let mut payload = vec![0xff, 0xff, 0];
            payload.extend(&element);
            if !sequence {
                payload.extend([0, 0, 1]);
            }
            payload.extend(&element);
            let message = Message::try_from((id, payload.as_slice()))?;
            let mut objects = message.into_iter();
            assert_eq!(objects.len(), 2);
            let first = Object {
                address: Address::from([0xff, 0xff, 0]),
                value,
                time,
            };
            let second = Object {
                address: Address::from([0, 0, 1]),
                value,
                time,
            };
            assert_eq!(objects.next(), Some(first), "{type_id:?}");
            assert_eq!(objects.len(), 1);
            assert_eq!(objects.next(), Some(second), "{type_id:?}");
            assert_eq!(objects.next(), None);
            assert_eq!(objects.next(), None);
            let objects = [first, second];
            let mut encoded = [0xcc; 256];
            let used = Encoding {
                identifier: id,
                objects: &objects,
            }
            .write(&mut encoded)?;
            assert_eq!(
                &encoded[..IDENTIFIER_BYTES],
                &<[u8; IDENTIFIER_BYTES]>::from(id)
            );
            assert_eq!(&encoded[IDENTIFIER_BYTES..used], payload.as_slice());
            assert!(encoded[used..].iter().all(|byte| *byte == 0xcc));
            for invalid in [payload[..payload.len() - 1].to_vec(), {
                let mut trailing = payload.clone();
                trailing.push(0);
                trailing
            }] {
                assert!(matches!(
                    Message::try_from((id, invalid.as_slice())),
                    Err(Error::Asdu(_))
                ));
            }
        }
    }
    Ok(())
}

/// Reserved/source flags survive decoding, while explicit construction denies state/sequence truncation.
#[test]
fn descriptors_preserve_independent_original_bits_and_protection_event_positions(
) -> Result<(), Box<dyn StdError>> {
    for octet in 0..=u8::MAX {
        let flags = QualityFlags::from(octet);
        assert_eq!(u8::from(flags), octet & 0xf0);
        assert_eq!(flags.invalid, octet >= 128);
        assert_eq!(flags.non_topical, octet / 64 % 2 == 1);
        assert_eq!(flags.substituted, octet / 32 % 2 == 1);
        assert_eq!(flags.blocked, octet / 16 % 2 == 1);
        let single = SinglePoint::from(octet);
        assert_eq!(u8::from(single), octet);
        assert_eq!(single.state(), octet % 2 == 1);
        assert_eq!(
            u8::from(SinglePoint::new(single.state(), flags)),
            (octet / 16 * 16) | (octet % 2)
        );
        assert_eq!(u8::from(DoublePoint::from(octet)), octet);
        assert_eq!(u8::from(DoublePoint::from(octet).state()), octet & 3);
        let descriptor = QualityDescriptor::from(octet);
        assert_eq!(u8::from(descriptor), octet);
        assert_eq!(descriptor.overflow(), octet % 2 == 1);
        assert_eq!(
            u8::from(QualityDescriptor::new(flags, descriptor.overflow())),
            (octet / 16 * 16) | (octet % 2)
        );
        let start = StartEvents::from(octet);
        assert_eq!(start.general(), octet & 1 != 0);
        assert_eq!(start.phase_l1(), octet & 2 != 0);
        assert_eq!(start.phase_l2(), octet & 4 != 0);
        assert_eq!(start.phase_l3(), octet & 8 != 0);
        assert_eq!(start.earth_current(), octet & 16 != 0);
        assert_eq!(start.reverse(), octet & 32 != 0);
        assert_eq!(u8::from(start), octet);
        let output = OutputCircuits::from(octet);
        assert_eq!(output.general(), octet & 1 != 0);
        assert_eq!(output.phase_l1(), octet & 2 != 0);
        assert_eq!(output.phase_l2(), octet & 4 != 0);
        assert_eq!(output.phase_l3(), octet & 8 != 0);
        assert_eq!(u8::from(output), octet);
        let event = ProtectionEvent::from(octet);
        let standalone = ProtectionQuality::from(octet);
        let quality = ProtectionQuality::from(event);
        assert_eq!(u8::from(standalone), octet);
        assert_eq!(standalone.elapsed_invalid(), octet / 8 % 2 == 1);
        assert_eq!(u8::from(event), octet);
        assert_eq!(event.state(), octet & 3);
        assert_eq!(quality.elapsed_invalid(), octet & 8 != 0);
        assert_eq!(u8::from(quality), octet & 0xfc);
        let position = StepPosition::from(octet);
        assert_eq!(u8::from(position), octet);
        assert_eq!(position.transient(), octet >= 128);
    }
    assert!(DoubleState::try_from(4).is_err());
    assert!(CounterReading::new(1, 32, false, false, false).is_err());
    for descriptor in 0..=u8::MAX {
        for ([lo, b1, b2, hi], value) in [
            ([0, 0, 0, 0x80], i32::MIN),
            ([0xff, 0xff, 0xff, 0xff], -1),
            ([0xff, 0xff, 0xff, 0x7f], i32::MAX),
        ] {
            let wire = [lo, b1, b2, hi, descriptor];
            let counter = CounterReading::from(wire);
            assert_eq!(counter.value(), value);
            assert_eq!(counter.sequence(), descriptor % 32);
            assert_eq!(counter.carry(), descriptor / 32 % 2 == 1);
            assert_eq!(counter.adjusted(), descriptor / 64 % 2 == 1);
            assert_eq!(counter.invalid(), descriptor >= 128);
            assert_eq!(counter.descriptor(), descriptor);
            assert_eq!(<[u8; 5]>::from(counter), wire);
            assert_eq!(
                CounterReading::new(
                    value,
                    descriptor % 32,
                    descriptor / 32 % 2 == 1,
                    descriptor / 64 % 2 == 1,
                    descriptor >= 128
                )?,
                counter
            );
        }
    }
    Ok(())
}

/// Wrong type/time/count/address/budget cannot produce any partial output or decoded object.
#[test]
fn complete_object_admission_and_encoding_fail_before_mutation() -> Result<(), Box<dyn StdError>> {
    let point = Object {
        address: Address::from([1, 0, 0]),
        value: Value::Single(SinglePoint::new(true, QualityFlags::default())),
        time: None,
    };
    let mut output = [0xab; 256];
    let id = identifier(TypeId::M_SP_TB_1, false, 1)?;
    assert!(matches!(
        Encoding {
            identifier: id,
            objects: &[point]
        }
        .write(&mut output),
        Err(Error::Object(TypeId::M_SP_TB_1))
    ));
    let mut partial = point;
    partial.time = Some(Source::Partial(Partial::from([1, 2, 3])));
    assert!(matches!(
        Encoding {
            identifier: id,
            objects: &[partial]
        }
        .write(&mut output),
        Err(Error::Object(_))
    ));
    let mut full = point;
    full.time = Some(Source::Full(Full::from([0xd2, 4, 18, 3, 5, 6, 26])));
    let id = identifier(TypeId::M_SP_TB_1, false, 2)?;
    assert!(matches!(
        Encoding {
            identifier: id,
            objects: &[full, partial],
        }
        .write(&mut output),
        Err(Error::Object(TypeId::M_SP_TB_1))
    ));
    let mut wrong_value = point;
    wrong_value.value = Value::Double(DoublePoint::new(DoubleState::On, QualityFlags::default()));
    let id = identifier(TypeId::M_SP_NA_1, false, 1)?;
    assert!(matches!(
        Encoding {
            identifier: id,
            objects: &[wrong_value]
        }
        .write(&mut output),
        Err(Error::Object(_))
    ));
    assert!(Encoding {
        identifier: id,
        objects: &[]
    }
    .write(&mut output)
    .is_err());
    let id = identifier(TypeId::M_SP_NA_1, true, 2)?;
    let mut gap = point;
    gap.address = Address::from([3, 0, 0]);
    assert!(matches!(
        Encoding {
            identifier: id,
            objects: &[point, gap]
        }
        .write(&mut output),
        Err(Error::Asdu(AsduError::SequenceAddress))
    ));
    let mut boundary = point;
    boundary.address = Address::MAX;
    let mut wrapped = point;
    wrapped.address = Address::default();
    assert!(Encoding {
        identifier: id,
        objects: &[boundary, wrapped]
    }
    .write(&mut output)
    .is_err());
    assert!(Message::try_from((id, &[0xff, 0xff, 0xff, 1, 0][..])).is_err());
    let id = identifier(TypeId::M_SP_NA_1, false, 1)?;
    assert!(matches!(
        Encoding {
            identifier: id,
            objects: &[point]
        }
        .write(&mut output[..9]),
        Err(Error::Buffer {
            required: 10,
            available: 9
        })
    ));
    let too_large = [point; 127];
    let id = identifier(TypeId::M_SP_NA_1, false, 127)?;
    assert!(matches!(
        Encoding {
            identifier: id,
            objects: &too_large
        }
        .write(&mut output),
        Err(Error::Asdu(AsduError::Payload))
    ));
    assert!(output.iter().all(|byte| *byte == 0xab));
    let id = identifier(TypeId::C_SC_NA_1, false, 1)?;
    assert!(matches!(
        Message::try_from((id, &[1, 0, 0, 1][..])),
        Err(Error::Type(TypeId::C_SC_NA_1))
    ));
    assert!(VariableStructure::try_from((false, 128)).is_err());
    Ok(())
}

/// Original single-point/float golden vectors and builder failures survive the driver module removal.
#[test]
fn migrated_driver_golden_vectors_preserve_blocking_and_explicit_source_time(
) -> Result<(), Box<dyn StdError>> {
    for (sequence, payload) in [
        (false, &[1, 0, 0, 0x11, 2, 0, 0, 0x10][..]),
        (true, &[1, 0, 0, 0x11, 0x10][..]),
    ] {
        let mut id = identifier(TypeId::M_SP_NA_1, sequence, 2)?;
        id.transmission.test = false;
        id.transmission.cause = Cause::Background;
        id.originator = 0;
        let points = Message::try_from((id, payload))?
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(points[0].value, Value::Single(SinglePoint::from(0x11)));
        assert_eq!(points[1].value, Value::Single(SinglePoint::from(0x10)));
        let mut encoded = [0; 32];
        let used = Encoding {
            identifier: id,
            objects: &points,
        }
        .write(&mut encoded)?;
        assert_eq!(
            &encoded[..IDENTIFIER_BYTES],
            &[1, if sequence { 0x82 } else { 2 }, 2, 0, 0x34, 0x12]
        );
        assert_eq!(&encoded[IDENTIFIER_BYTES..used], payload);
    }
    let time = [1, 2, 3, 4, 0x65, 6, 0x13];
    let mut payload = vec![1, 0, 0, 0x11];
    payload.extend(time);
    payload.extend([2, 0, 0, 0x10]);
    payload.extend(time);
    let id = identifier(TypeId::M_SP_TB_1, false, 2)?;
    for point in Message::try_from((id, payload.as_slice()))? {
        assert_eq!(point.time, Some(Source::Full(Full::from(time))));
    }
    let id = identifier(TypeId::M_SP_TA_1, false, 2)?;
    let payload = [1, 0, 0, 0x11, 1, 2, 3, 2, 0, 0, 0x10, 1, 2, 3];
    for point in Message::try_from((id, payload.as_slice()))? {
        assert_eq!(point.time, Some(Source::Partial(Partial::from([1, 2, 3]))));
    }
    for (sequence, payload) in [
        (
            false,
            &[
                1, 0, 0, 0, 0, 0xc8, 0x42, 0x10, 2, 0, 0, 0, 0, 0xca, 0x42, 0x10,
            ][..],
        ),
        (
            true,
            &[1, 0, 0, 0, 0, 0xc8, 0x42, 0x10, 0, 0, 0xca, 0x42, 0x10][..],
        ),
    ] {
        let id = identifier(TypeId::M_ME_NC_1, sequence, 2)?;
        let points = Message::try_from((id, payload))?
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(
            points[0].value,
            Value::ShortFloat {
                bits: 100f32.to_bits(),
                quality: QualityDescriptor::from(0x10)
            }
        );
        assert_eq!(
            points[1].value,
            Value::ShortFloat {
                bits: 101f32.to_bits(),
                quality: QualityDescriptor::from(0x10)
            }
        );
    }
    Ok(())
}

/// NaNs, negative zero and malformed source calendars stay byte-exact instead of becoming defaults.
#[test]
fn raw_float_payloads_and_invalid_source_time_are_not_normalized() -> Result<(), Box<dyn StdError>>
{
    for bits in [0x80000000u32, 0x7fc01234, 0xffc0abcd, 0x7f800000] {
        let mut payload = vec![7, 0, 1];
        payload.extend(bits.to_le_bytes());
        payload.push(0x91);
        payload.extend([0xff, 0xff, 0xff, 0xff, 0, 0, 0xff]);
        let id = identifier(TypeId::M_ME_TF_1, false, 1)?;
        let objects = Message::try_from((id, payload.as_slice()))?
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(
            objects[0].value,
            Value::ShortFloat {
                bits,
                quality: QualityDescriptor::from(0x91)
            }
        );
        let Some(Source::Full(time)) = objects[0].time else {
            return Err("full time absent".into());
        };
        assert!(!time.fields_valid());
        let mut encoded = [0; 32];
        let used = Encoding {
            identifier: id,
            objects: &objects,
        }
        .write(&mut encoded)?;
        assert_eq!(&encoded[IDENTIFIER_BYTES..used], payload.as_slice());
    }
    Ok(())
}
