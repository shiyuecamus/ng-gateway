use command::{Error as CommandError, Message as CommandMessage};
use file::{
    Encoding as FileEncoding, Error as FileError, Message as FileMessage, Object as FileObject,
    Value as FileValue,
};
use ng_proto_iec104::{
    asdu::{Address, Cause, Identifier, Transmission, TypeId, VariableStructure, IDENTIFIER_BYTES},
    command,
    file::{self, Acknowledgement, Length, LogBoundary, ReadyQualifier, Status},
    information::{CounterReading, NormalizedValue},
    parameter::{self, Qualifier},
    security,
    time::Full,
};
use parameter::{Encoding, Error as ParameterError, Message, Object, Value};
use security::{
    Encoding as SecurityEncoding, Message as SecurityMessage, Object as SecurityObject,
};
use std::error::Error;

fn identity(kind: TypeId, sequence: bool, count: usize) -> Result<Identifier, Box<dyn Error>> {
    Ok(Identifier {
        type_id: kind,
        variable: VariableStructure::try_from((sequence, count))?,
        transmission: Transmission {
            test: true,
            negative: true,
            cause: Cause::FileTransfer,
        },
        originator: 9,
        common_address: 0x1234,
    })
}

fn parameter_cases() -> Vec<(TypeId, Value, Vec<u8>)> {
    vec![
        (
            TypeId::P_ME_NA_1,
            Value::Normalized {
                value: NormalizedValue::from(-16384),
                qualifier: Qualifier::from(0xc3),
            },
            vec![0, 0xc0, 0xc3],
        ),
        (
            TypeId::P_ME_NB_1,
            Value::Scaled {
                value: -12345,
                qualifier: Qualifier::from(0x84),
            },
            vec![0xc7, 0xcf, 0x84],
        ),
        (
            TypeId::P_ME_NC_1,
            Value::ShortFloat {
                bits: (-2.5f32).to_bits(),
                qualifier: Qualifier::from(0x43),
            },
            vec![0, 0, 0x20, 0xc0, 0x43],
        ),
        (TypeId::P_AC_NA_1, Value::Activation(3), vec![3]),
    ]
}

/// Original QPM high flags cannot become KPA; all four layouts keep COT/PN/Test and full IOA.
#[test]
fn parameter_native_vectors_and_atomic_denial_preserve_original_domains(
) -> Result<(), Box<dyn Error>> {
    for (kind, value, bytes) in parameter_cases() {
        for address in [7, 0x010007, 0xffffff] {
            let id = identity(kind, false, 1)?;
            let object = Object {
                address: Address::try_from(address)?,
                value,
            };
            let mut expected = <[u8; 3]>::from(object.address).to_vec();
            expected.extend(&bytes);
            let message = Message::try_from((id, expected.as_slice()))?;
            assert_eq!(message.identifier(), id);
            assert_eq!(message.into_iter().collect::<Vec<_>>(), vec![object]);
            let mut output = [0xaa; 256];
            let used = Encoding {
                identifier: id,
                objects: &[object],
            }
            .write(&mut output)?;
            assert_eq!(&output[IDENTIFIER_BYTES..used], expected);
            assert_eq!(output[used], 0xaa);
            assert!(Message::try_from((id, &expected[..expected.len() - 1])).is_err());
            let mut extra = expected.clone();
            extra.push(0);
            assert!(Message::try_from((id, extra.as_slice())).is_err());
            let mut small = [0xbb; 5];
            assert!(matches!(
                Encoding {
                    identifier: id,
                    objects: &[object]
                }
                .write(&mut small),
                Err(ParameterError::Buffer { .. })
            ));
            assert_eq!(small, [0xbb; 5]);
            let bad = Object {
                address: object.address,
                value: if kind == TypeId::P_AC_NA_1 {
                    Value::Scaled {
                        value: 0,
                        qualifier: Qualifier::from(0),
                    }
                } else {
                    Value::Activation(0)
                },
            };
            assert!(matches!(
                Encoding {
                    identifier: id,
                    objects: &[bad]
                }
                .write(&mut output),
                Err(ParameterError::Object(_))
            ));
            assert_eq!(&output[IDENTIFIER_BYTES..used], expected);
        }
    }
    let qualifier = Qualifier::from(0xc3);
    assert_eq!(qualifier.kind(), 3);
    assert!(qualifier.locally_changed());
    assert!(!qualifier.in_operation());
    Ok(())
}

fn file_cases() -> Vec<(TypeId, FileValue<'static>, Vec<u8>)> {
    let time = Full::from([0xd2, 4, 0xd2, 0x83, 0xa5, 6, 26]);
    let other = Full::from([0xff, 0xff, 63, 31, 0, 0, 255]);
    let length = Length::from([0x56, 0x34, 0x12]);
    let file_name = 0xabcd;
    let section = 0xef;
    let mut directory = vec![0xcd, 0xab, 0x56, 0x34, 0x12, 0xe3];
    directory.extend(<[u8; 7]>::from(time));
    let mut query = vec![0xcd, 0xab];
    query.extend(<[u8; 7]>::from(time));
    query.extend(<[u8; 7]>::from(other));
    vec![
        (
            TypeId::F_FR_NA_1,
            FileValue::Ready {
                file_name,
                length,
                qualifier: ReadyQualifier::from(0x83),
            },
            vec![0xcd, 0xab, 0x56, 0x34, 0x12, 0x83],
        ),
        (
            TypeId::F_SR_NA_1,
            FileValue::SectionReady {
                file_name,
                section,
                length,
                qualifier: ReadyQualifier::from(0x84),
            },
            vec![0xcd, 0xab, 0xef, 0x56, 0x34, 0x12, 0x84],
        ),
        (
            TypeId::F_SC_NA_1,
            FileValue::CallSelect {
                file_name,
                section,
                qualifier: 7,
            },
            vec![0xcd, 0xab, 0xef, 7],
        ),
        (
            TypeId::F_LS_NA_1,
            FileValue::Last {
                file_name,
                section,
                qualifier: 4,
                checksum: 0xa7,
            },
            vec![0xcd, 0xab, 0xef, 4, 0xa7],
        ),
        (
            TypeId::F_AF_NA_1,
            FileValue::Acknowledgement {
                file_name,
                section,
                qualifier: Acknowledgement::from(0x42),
            },
            vec![0xcd, 0xab, 0xef, 0x42],
        ),
        (
            TypeId::F_SG_NA_1,
            FileValue::Segment {
                file_name,
                section,
                data: &[0, 0x68, 0xff, 1, 0],
            },
            vec![0xcd, 0xab, 0xef, 5, 0, 0x68, 0xff, 1, 0],
        ),
        (
            TypeId::F_DR_TA_1,
            FileValue::Directory {
                file_name,
                length,
                status: Status::from(0xe3),
                creation_time: time,
            },
            directory,
        ),
        (
            TypeId::F_SC_NB_1,
            FileValue::QueryLog {
                file_name,
                range_start: LogBoundary::from(time),
                range_stop: LogBoundary::from(other),
            },
            query,
        ),
    ]
}

/// All eight file object layouts preserve qualifier/error/status, both range bounds and binary segment data.
#[test]
fn file_native_vectors_and_output_denials_keep_every_octet() -> Result<(), Box<dyn Error>> {
    for (kind, value, bytes) in file_cases() {
        for address in [7, 0x010007, 0xffffff] {
            let id = identity(kind, false, 1)?;
            let object = FileObject {
                address: Address::try_from(address)?,
                value,
            };
            let mut expected = <[u8; 3]>::from(object.address).to_vec();
            expected.extend(&bytes);
            let message = FileMessage::try_from((id, expected.as_slice()))?;
            assert_eq!(message.identifier(), id);
            assert_eq!(message.into_iter().collect::<Vec<_>>(), vec![object]);
            let mut output = [0xaa; 256];
            let used = FileEncoding {
                identifier: id,
                objects: &[object],
            }
            .write(&mut output)?;
            assert_eq!(&output[IDENTIFIER_BYTES..used], expected);
            assert_eq!(output[used], 0xaa);
            let saved = output;
            assert!(FileMessage::try_from((id, &expected[..expected.len() - 1])).is_err());
            let mut extra = expected.clone();
            extra.push(0);
            assert!(FileMessage::try_from((id, extra.as_slice())).is_err());
            let mut small = [0xbb; 5];
            assert!(matches!(
                FileEncoding {
                    identifier: id,
                    objects: &[object]
                }
                .write(&mut small),
                Err(FileError::Buffer { .. })
            ));
            assert_eq!(small, [0xbb; 5]);
            let bad = FileObject {
                address: object.address,
                value: if kind == TypeId::F_SC_NB_1 {
                    FileValue::CallSelect {
                        file_name: 1,
                        section: 1,
                        qualifier: 1,
                    }
                } else {
                    FileValue::QueryLog {
                        file_name: 1,
                        range_start: LogBoundary::from(Full::from([0; 7])),
                        range_stop: LogBoundary::from(Full::from([0; 7])),
                    }
                },
            };
            assert!(matches!(
                FileEncoding {
                    identifier: id,
                    objects: &[bad]
                }
                .write(&mut output),
                Err(FileError::Object(_))
            ));
            assert_eq!(output, saved);
        }
    }
    let status = Status::from(0xe3);
    assert_eq!(status.status(), 3);
    assert!(status.last_file() && status.subdirectory() && status.transfer_active());
    let ack = Acknowledgement::from(0x42);
    assert_eq!((ack.kind(), ack.error()), (2, 4));
    assert!(!ReadyQualifier::from(0x83).ready());
    assert!(matches!(
        Length::try_from(0x01000000),
        Err(FileError::Length(0x01000000))
    ));
    Ok(())
}

/// Exact maximum segments remain borrowed; overrun, trailing bytes and output mutation fail atomically.
#[test]
fn segment_byte_budget_borrowing_and_unbounded_archive_edges_are_explicit(
) -> Result<(), Box<dyn Error>> {
    let id = identity(TypeId::F_SG_NA_1, false, 1)?;
    for length in [0, 1, 7, file::MAX_SEGMENT_BYTES] {
        let bytes = (0..length).map(|v| v as u8).collect::<Vec<_>>();
        let object = FileObject {
            address: Address::MAX,
            value: FileValue::Segment {
                file_name: 0xffff,
                section: 0xff,
                data: &bytes,
            },
        };
        let mut output = [0xab; 256];
        let used = FileEncoding {
            identifier: id,
            objects: &[object],
        }
        .write(&mut output)?;
        let decoded = FileMessage::try_from((id, &output[6..used]))?
            .into_iter()
            .next()
            .ok_or("segment absent")?;
        let FileValue::Segment { data, .. } = decoded.value else {
            return Err("not a segment".into());
        };
        assert_eq!(data, bytes);
        assert_eq!(data.as_ptr(), output[13..used].as_ptr());
        assert_eq!(output[used], 0xab);
    }
    let oversized = vec![0u8; file::MAX_SEGMENT_BYTES + 1];
    let object = FileObject {
        address: Address::MAX,
        value: FileValue::Segment {
            file_name: 0,
            section: 0,
            data: &oversized,
        },
    };
    let mut output = [0xab; 256];
    assert!(FileEncoding {
        identifier: id,
        objects: &[object]
    }
    .write(&mut output)
    .is_err());
    assert_eq!(output, [0xab; 256]);
    let id = identity(TypeId::F_SC_NB_1, false, 1)?;
    let open = LogBoundary::from(Full::from([0; 7]));
    assert!(open.time().is_none());
    let object = FileObject {
        address: Address::MAX,
        value: FileValue::QueryLog {
            file_name: 0xffff,
            range_start: open,
            range_stop: open,
        },
    };
    let used = FileEncoding {
        identifier: id,
        objects: &[object],
    }
    .write(&mut output)?;
    assert_eq!(
        FileMessage::try_from((id, &output[6..used]))?
            .into_iter()
            .collect::<Vec<_>>(),
        vec![object]
    );
    Ok(())
}

/// Security statistics preserve AID separately from CA/IOA and retain every counter/time bit.
#[test]
fn security_statistics_and_directory_sequences_cross_complete_address_boundaries(
) -> Result<(), Box<dyn Error>> {
    let time = Full::from([0xd2, 4, 0xd2, 0x83, 0xa5, 6, 26]);
    for sequence in [false, true] {
        let id = identity(TypeId::S_IT_TC_1, sequence, 2)?;
        let objects = [Address::from([0xff, 0xff, 0]), Address::from([0, 0, 1])].map(|address| {
            SecurityObject {
                address,
                association_id: 0xbeef,
                counter: CounterReading::from([0xc7, 0xcf, 0xff, 0xff, 0xff]),
                time,
            }
        });
        let mut output = [0xab; 256];
        let used = SecurityEncoding {
            identifier: id,
            objects: &objects,
        }
        .write(&mut output)?;
        let message = SecurityMessage::try_from((id, &output[6..used]))?;
        assert_eq!(message.identifier(), id);
        assert_eq!(message.into_iter().collect::<Vec<_>>(), objects);
        assert!(SecurityMessage::try_from((id, &output[6..used - 1])).is_err());
        let value = FileValue::Directory {
            file_name: 0xffff,
            length: Length::from([0xff; 3]),
            status: Status::from(0xe3),
            creation_time: time,
        };
        let objects = [
            FileObject {
                address: objects[0].address,
                value,
            },
            FileObject {
                address: objects[1].address,
                value,
            },
        ];
        let dir = identity(TypeId::F_DR_TA_1, sequence, 2)?;
        let used = FileEncoding {
            identifier: dir,
            objects: &objects,
        }
        .write(&mut output)?;
        assert_eq!(
            FileMessage::try_from((dir, &output[6..used]))?
                .into_iter()
                .collect::<Vec<_>>(),
            objects
        );
    }
    let id = identity(TypeId::S_IT_TC_1, true, 2)?;
    let objects = [
        SecurityObject {
            address: Address::MAX,
            association_id: 1,
            counter: CounterReading::from([0; 5]),
            time,
        },
        SecurityObject {
            address: Address::from([0, 0, 0]),
            association_id: 1,
            counter: CounterReading::from([0; 5]),
            time,
        },
    ];
    let mut output = [0xab; 256];
    assert!(SecurityEncoding {
        identifier: id,
        objects: &objects
    }
    .write(&mut output)
    .is_err());
    assert_eq!(output, [0xab; 256]);
    Ok(())
}

/// Reserved/private parameter facts and IEEE754 payloads remain inspectable without numeric normalization.
#[test]
fn parameter_qualifier_and_float_payloads_survive_all_original_codes() -> Result<(), Box<dyn Error>>
{
    let id = identity(TypeId::P_ME_NC_1, false, 1)?;
    for qualifier in 0..=u8::MAX {
        let qpm = Qualifier::from(qualifier);
        assert_eq!(qpm.kind(), qualifier % 64);
        assert_eq!(qpm.locally_changed(), qualifier / 64 % 2 == 1);
        assert_eq!(qpm.in_operation(), qualifier < 128);
        assert_eq!(u8::from(qpm), qualifier);
        for bits in [0x80000000, 0x7fa01234, 0xffcabcde, 0x7f800000, 0xff800000] {
            let object = Object {
                address: Address::MAX,
                value: Value::ShortFloat {
                    bits,
                    qualifier: qpm,
                },
            };
            let mut output = [0xab; 32];
            let used = Encoding {
                identifier: id,
                objects: &[object],
            }
            .write(&mut output)?;
            assert_eq!(
                Message::try_from((id, &output[6..used]))?
                    .into_iter()
                    .collect::<Vec<_>>(),
                vec![object]
            );
        }
    }
    Ok(())
}

/// File status and acknowledgement nibbles remain facts. Parameter activation cannot enter control.
#[test]
fn file_and_activation_qualifiers_preserve_the_complete_received_octet(
) -> Result<(), Box<dyn Error>> {
    let activation = identity(TypeId::P_AC_NA_1, false, 1)?;
    for octet in 0..=u8::MAX {
        let ready = ReadyQualifier::from(octet);
        let acknowledgement = Acknowledgement::from(octet);
        let status = Status::from(octet);
        assert_eq!(u8::from(ready), octet);
        assert_eq!(ready.ready(), octet < 128);
        assert_eq!(u8::from(acknowledgement), octet);
        assert_eq!(acknowledgement.kind(), octet % 16);
        assert_eq!(acknowledgement.error(), octet / 16);
        assert_eq!(u8::from(status), octet);
        assert_eq!(status.status(), octet % 32);
        assert_eq!(status.last_file(), octet / 32 % 2 == 1);
        assert_eq!(status.subdirectory(), octet / 64 % 2 == 1);
        assert_eq!(status.transfer_active(), octet >= 128);

        let wire = [0xff, 0xff, 0xff, octet];
        let values = Message::try_from((activation, wire.as_slice()))?
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            [Object {
                address: Address::MAX,
                value: Value::Activation(octet),
            }]
        );
        let mut reproduced = [0xa5; 16];
        let length = Encoding {
            identifier: activation,
            objects: &values,
        }
        .write(&mut reproduced)?;
        assert_eq!(&reproduced[IDENTIFIER_BYTES..length], &wire);
        assert!(matches!(
            CommandMessage::try_from((activation, wire.as_slice())),
            Err(CommandError::Type(TypeId::P_AC_NA_1))
        ));
    }
    Ok(())
}
