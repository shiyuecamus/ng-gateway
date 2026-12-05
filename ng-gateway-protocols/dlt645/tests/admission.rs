//! Independent original byte shapes and qualified original read lifecycle regressions.

use bytes::{Bytes, BytesMut};
use ng_proto_dlt645::{
    address::Address,
    bcd::Number,
    control::{Control, Function, Version},
    di::Di,
    error::Error,
    frame::{Frame, Scan},
    read::{Limits, Read},
    request::{Request, Security},
};
use std::{
    error::Error as StdError,
    str as std_str,
    time::{Duration, Instant},
};

fn security() -> Security {
    Security {
        password: [4, 1, 2, 3],
        operator: [4, 5, 6, 7],
    }
}

#[test]
fn wrong_original_sequence_and_unadmitted_security_calendar_profiles_fail_before_reuse(
) -> Result<(), Box<dyn StdError>> {
    let address = "000000000001".parse()?;
    let now = Instant::now();
    let mut read = Read::new(
        Version::V2007,
        address,
        Di(1),
        Limits {
            frames: 3,
            bytes: 4,
        },
        now + Duration::from_secs(1),
        now,
    )?;
    read.sent(now)?;
    read.accept(
        &Frame {
            address,
            control: Control(0xb1),
            data: Bytes::from_static(&[1, 0, 0, 0, 0x12]),
        },
        now,
    )?;
    read.sent(now)?;
    assert!(matches!(
        read.accept(
            &Frame {
                address,
                control: Control(0x92),
                data: Bytes::from_static(&[1, 0, 0, 0, 0x34, 2])
            },
            now
        ),
        Err(Error::Field {
            field: "response sequence",
            value: 2
        })
    ));
    assert!(read.sent(now).is_err());
    let cipher = Security {
        password: [0x98, 0, 0, 0],
        operator: [0; 4],
    };
    assert!(matches!(
        Request::write(Version::V2007, address, Di(1), &[0], cipher),
        Err(Error::Unsupported { .. })
    ));
    assert!(Request::freeze(Version::V2007, address, [0x30, 0x12, 0x31, 0x04]).is_err());
    assert!(Request::freeze(Version::V2007, address, [0x30, 0x99, 0x01, 0x99]).is_err());
    for pattern in [
        [0x99; 4],
        [0x30, 0x99, 0x99, 0x99],
        [0x30, 0x12, 0x99, 0x99],
        [0x30, 0x12, 0x31, 0x99],
    ] {
        Request::freeze(Version::V2007, address, pattern)?;
    }
    Ok(())
}

#[test]
fn twenty_four_unmodified_c_builder_requests_match_native_versions_and_address_bytes(
) -> Result<(), Box<dyn StdError>> {
    let mut count = 0;
    for row in include_str!("fixtures/independent-c-requests.tsv").lines() {
        let fields = row.split('\t').collect::<Vec<_>>();
        assert_eq!(fields.len(), 4);
        let version = match fields[0] {
            "1997" => Version::V1997,
            "2007" => Version::V2007,
            _ => return Err("invalid original oracle edition".into()),
        };
        let di = fields[1].parse::<Di>()?;
        let parse = |text: &str| {
            text.as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    Ok::<_, Box<dyn StdError>>(u8::from_str_radix(std_str::from_utf8(pair)?, 16)?)
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let address = Address::try_from(<[u8; 6]>::try_from(parse(fields[2])?.as_slice())?)?;
        assert_eq!(
            Request::read(version, address, di)?.wire().as_ref(),
            parse(fields[3])?
        );
        count += 1;
    }
    assert_eq!(count, 24);
    Ok(())
}

#[test]
fn original_request_codes_and_di_widths_match_manual_byte_vectors() -> Result<(), Box<dyn StdError>>
{
    let address = "000000000001".parse()?;
    assert_eq!(
        Request::read(Version::V1997, address, Di(0x9010))?
            .wire()
            .as_ref(),
        [0x68, 1, 0, 0, 0, 0, 0, 0x68, 1, 2, 0x43, 0xc3, 0xda, 0x16]
    );
    assert_eq!(
        Request::read(Version::V2007, address, Di(0x02010100))?
            .wire()
            .as_ref(),
        [0x68, 1, 0, 0, 0, 0, 0, 0x68, 0x11, 4, 0x33, 0x34, 0x34, 0x35, 0xb6, 0x16]
    );
    assert!(matches!(
        Request::read(Version::V1997, address, Di(0x12349010)),
        Err(Error::Field {
            field: "1997 DI width",
            ..
        })
    ));
    assert!(Control(0x81).function(Version::V2007).is_err());
    assert!(Control(0x91).function(Version::V1997).is_err());
    assert!(Function::Freeze.code(Version::V1997).is_err());
    assert!(Function::Reread.code(Version::V2007).is_err());
    Ok(())
}

#[test]
fn checksum_noise_and_every_exact_transport_split_preserve_one_native_frame(
) -> Result<(), Box<dyn StdError>> {
    let raw = [
        0x68, 1, 0, 0, 0, 0, 0, 0x68, 0x11, 4, 0x33, 0x34, 0x34, 0x35, 0xb6, 0x16,
    ];
    for split in 0..raw.len() {
        assert!(matches!(
            Scan::inspect(&raw[..split]),
            Scan::More { discard: 0 }
        ));
    }
    let mut stream = vec![0xfe, 0xfe, 0xfe, 0xfe, 0x68, 0x99];
    let prefix = stream.len();
    stream.extend_from_slice(&raw);
    // A malformed second start is skipped; the complete original frame is retained exactly.
    assert_eq!(
        Scan::inspect(&stream),
        Scan::Complete {
            discard: prefix,
            bytes: raw.len()
        }
    );
    let frame = Frame::decode(BytesMut::from(raw.as_slice()), Version::V2007)?;
    assert_eq!(frame.data.as_ref(), [0, 1, 1, 2]);
    let mut corrupt = raw;
    corrupt[14] ^= 1;
    assert!(matches!(
        Frame::decode(BytesMut::from(corrupt.as_slice()), Version::V2007),
        Err(Error::Checksum)
    ));
    Ok(())
}

#[test]
fn exact_bcd_sign_width_and_large_integer_magnitude_do_not_use_floating_point(
) -> Result<(), Box<dyn StdError>> {
    for (number, width, signed, expected) in [
        (
            Number {
                magnitude: 1234,
                negative: false,
            },
            4,
            false,
            vec![0x34, 0x12, 0, 0],
        ),
        (
            Number {
                magnitude: 800,
                negative: true,
            },
            2,
            true,
            vec![0, 0x88],
        ),
        (
            Number {
                magnitude: 9_999_999_999_999_999,
                negative: false,
            },
            8,
            false,
            vec![0x99; 8],
        ),
    ] {
        let raw = number.encode(width, signed)?;
        assert_eq!(raw.as_ref(), expected);
        assert_eq!(Number::decode(&raw, signed)?, number);
    }
    assert!(Number::decode(&[0xfa], false).is_err());
    assert!(Number {
        magnitude: 80,
        negative: false
    }
    .encode(1, true)
    .is_err());
    assert!(Number {
        magnitude: 100,
        negative: false
    }
    .encode(1, false)
    .is_err());
    assert!(Number {
        magnitude: 1,
        negative: true
    }
    .encode(2, false)
    .is_err());
    Ok(())
}

#[test]
fn continuation_strips_only_proven_di_and_sequence_and_never_changes_original_deadline(
) -> Result<(), Box<dyn StdError>> {
    let address = "000000000001".parse()?;
    let now = Instant::now();
    let mut read = Read::new(
        Version::V2007,
        address,
        Di(0x02010100),
        Limits {
            frames: 3,
            bytes: 16,
        },
        now + Duration::from_secs(1),
        now,
    )?;
    read.sent(now)?;
    assert!(read
        .accept(
            &Frame {
                address,
                control: Control(0xb1),
                data: Bytes::from_static(&[0, 1, 1, 2, 0x34])
            },
            now
        )?
        .is_none());
    let request = Frame::decode(
        BytesMut::from(read.request().wire().as_ref()),
        Version::V2007,
    )?;
    assert_eq!(request.control.0, 0x12);
    assert_eq!(request.data.as_ref(), [0, 1, 1, 2, 1]);
    read.sent(now)?;
    assert_eq!(
        read.accept(
            &Frame {
                address,
                control: Control(0x92),
                data: Bytes::from_static(&[0, 1, 1, 2, 0x12, 1])
            },
            now
        )?
        .ok_or("missing complete value")?
        .as_ref(),
        [0x34, 0x12]
    );
    assert!(read.sent(now).is_err());
    Ok(())
}

#[test]
fn wrong_di_sequence_address_flags_exception_shape_and_budget_retire_original_read(
) -> Result<(), Box<dyn StdError>> {
    let address = "000000000001".parse::<Address>()?;
    let now = Instant::now();
    for frame in [
        Frame {
            address,
            control: Control(0x91),
            data: Bytes::from_static(&[1, 1, 1, 2, 0x34]),
        },
        Frame {
            address: "000000000002".parse()?,
            control: Control(0x91),
            data: Bytes::from_static(&[0, 1, 1, 2, 0x34]),
        },
        Frame {
            address,
            control: Control(0x11),
            data: Bytes::from_static(&[0, 1, 1, 2, 0x34]),
        },
        Frame {
            address,
            control: Control(0xd1),
            data: Bytes::new(),
        },
        Frame {
            address,
            control: Control(0xb1),
            data: Bytes::from_static(&[0, 1, 1, 2]),
        },
        Frame {
            address,
            control: Control(0x91),
            data: Bytes::from_static(&[0, 1, 1, 2, 1, 2, 3]),
        },
    ] {
        let mut read = Read::new(
            Version::V2007,
            address,
            Di(0x02010100),
            Limits {
                frames: 2,
                bytes: 2,
            },
            now + Duration::from_secs(1),
            now,
        )?;
        read.sent(now)?;
        assert!(read.accept(&frame, now).is_err());
        assert!(read.sent(now).is_err());
    }
    let mut read = Read::new(
        Version::V2007,
        address,
        Di(0x02010100),
        Limits {
            frames: 2,
            bytes: 2,
        },
        now + Duration::from_millis(10),
        now,
    )?;
    read.sent(now)?;
    let first = Frame {
        address,
        control: Control(0xb1),
        data: Bytes::from_static(&[0, 1, 1, 2, 1]),
    };
    read.accept(&first, now)?;
    assert!(matches!(
        read.sent(now + Duration::from_millis(10)),
        Err(Error::Deadline)
    ));
    let mut read = Read::new(
        Version::V2007,
        address,
        Di(0x02010100),
        Limits {
            frames: 1,
            bytes: 2,
        },
        now + Duration::from_secs(1),
        now,
    )?;
    read.sent(now)?;
    assert!(matches!(
        read.accept(&first, now),
        Err(Error::Capacity {
            resource: "logical response frames",
            ..
        })
    ));
    Ok(())
}

#[test]
fn maximum_clear_acknowledgement_and_error_bitmask_are_actual_edition_facts(
) -> Result<(), Box<dyn StdError>> {
    let address = "000000000001".parse()?;
    assert!(!Request::clear_maximum(Version::V1997, address, security())?.expects_response());
    let request = Request::clear_maximum(Version::V2007, address, security())?;
    assert!(request.expects_response());
    let frame = Frame::decode(BytesMut::from(request.wire().as_ref()), Version::V2007)?;
    assert_eq!(frame.data.as_ref(), [4, 1, 2, 3, 4, 5, 6, 7]);
    assert!(request
        .response(&Frame {
            address,
            control: Control(0x99),
            data: Bytes::new()
        })
        .is_ok());
    assert!(matches!(
        request.response(&Frame {
            address,
            control: Control(0xd9),
            data: Bytes::from_static(&[0x06])
        }),
        Err(Error::Exception { raw: 0x06 })
    ));
    assert!(Request::clear_meter(Version::V1997, address, security()).is_err());
    Ok(())
}
