use ng_proto_iec104::frame::{Error, Frame, Function, Header, Kind, Sequence, MAX_FRAME_BYTES};
use std::ptr;

/// Only the six assigned U functions and the single S layout are accepted.
#[test]
fn every_first_control_octet_keeps_the_exact_apci_class() -> Result<(), Error> {
    for raw in 0..=u8::MAX {
        if raw.is_multiple_of(2) {
            let wire = [0x68, 10, raw, 0xab, 0xfe, 0xff];
            let header = Header::try_from(wire)?;
            assert_eq!(header.octets(), &wire);
            assert_eq!(
                header.kind(),
                Kind::Information {
                    send: Sequence::try_from((0xab00 + u16::from(raw)) / 2)?,
                    receive: Sequence::try_from(32767)?,
                }
            );
            continue;
        }
        let wire = [0x68, 4, raw, 0, 0, 0];
        let expected = match raw {
            1 => Kind::Supervisory {
                receive: Sequence::try_from(0)?,
            },
            7 => Kind::Unnumbered(Function::StartActivation),
            11 => Kind::Unnumbered(Function::StartConfirmation),
            19 => Kind::Unnumbered(Function::StopActivation),
            35 => Kind::Unnumbered(Function::StopConfirmation),
            67 => Kind::Unnumbered(Function::TestActivation),
            131 => Kind::Unnumbered(Function::TestConfirmation),
            _ => {
                assert_eq!(Header::try_from(wire), Err(Error::Control));
                continue;
            }
        };
        let header = Header::try_from(wire)?;
        assert_eq!(header.kind(), expected);
        assert_eq!(header.octets(), &wire);
    }
    Ok(())
}

/// Outgoing semantic inputs cannot truncate an oversized body or manufacture reserved bits.
#[test]
fn outgoing_headers_preserve_exact_sequences_and_body_bounds() -> Result<(), Error> {
    let kind = Kind::Information {
        send: Sequence::try_from(32767)?,
        receive: Sequence::try_from(1)?,
    };
    assert_eq!(
        Header::try_from((kind, 6))?.octets(),
        &[0x68, 10, 0xfe, 0xff, 2, 0]
    );
    assert_eq!(Header::try_from((kind, 249))?.wire_len(), MAX_FRAME_BYTES);
    assert!(matches!(
        Header::try_from((kind, 250)),
        Err(Error::Length(254))
    ));
    assert!(matches!(
        Header::try_from((kind, usize::MAX)),
        Err(Error::Length(_))
    ));
    assert_eq!(Header::try_from((kind, 5)), Err(Error::Payload));
    assert_eq!(
        Header::try_from((
            Kind::Supervisory {
                receive: Sequence::try_from(1)?
            },
            0
        ))?
        .octets(),
        &[0x68, 4, 1, 0, 2, 0]
    );
    assert_eq!(
        Header::try_from((Kind::Unnumbered(Function::StopConfirmation), 0))?.octets(),
        &[0x68, 4, 0x23, 0, 0, 0]
    );
    assert_eq!(
        Header::try_from((Kind::Unnumbered(Function::StartActivation), 1)),
        Err(Error::Payload)
    );
    Ok(())
}

/// Golden layouts follow IEC TS60870-5-604:2016 table2, without a self-generated encoder oracle.
#[test]
fn independent_information_supervisory_and_all_unnumbered_vectors() -> Result<(), Error> {
    let bytes = [0x68, 10, 0xfe, 0xff, 0, 0, 1, 1, 3, 0, 1, 0];
    let frame = Frame::parse(&bytes)?.ok_or(Error::Payload)?;
    assert_eq!(
        frame.header().kind(),
        Kind::Information {
            send: Sequence::try_from(32767)?,
            receive: Sequence::try_from(0)?
        }
    );
    assert_eq!(frame.payload(), &bytes[6..]);
    assert!(ptr::eq(frame.payload().as_ptr(), bytes[6..].as_ptr()));
    assert_eq!(
        Header::try_from([0x68, 4, 1, 0, 0xfe, 0xff])?.kind(),
        Kind::Supervisory {
            receive: Sequence::try_from(32767)?
        }
    );
    for (control, function) in [
        (7, Function::StartActivation),
        (11, Function::StartConfirmation),
        (19, Function::StopActivation),
        (35, Function::StopConfirmation),
        (67, Function::TestActivation),
        (131, Function::TestConfirmation),
    ] {
        let header = Header::try_from([0x68, 4, control, 0, 0, 0])?;
        assert_eq!(header.kind(), Kind::Unnumbered(function));
        header.validate_payload(0)?;
        assert_eq!(header.validate_payload(1), Err(Error::Payload));
    }
    assert_eq!(Sequence::try_from(32768), Err(Error::Sequence(32768)));
    Ok(())
}

/// Every stream split stays unconsumed, and concatenated data yields one bounded frame view.
#[test]
fn splits_concatenation_and_advertised_size_are_bounded() -> Result<(), Error> {
    let bytes = [0x68, 10, 2, 0, 4, 0, 1, 1, 3, 0, 1, 0];
    for split in 0..bytes.len() {
        assert!(Frame::parse(&bytes[..split])?.is_none());
    }
    let mut joined = bytes.to_vec();
    joined.extend_from_slice(&[0x68, 4, 7, 0, 0, 0]);
    let first = Frame::parse(&joined)?.ok_or(Error::Payload)?;
    assert_eq!(first.header().wire_len(), bytes.len());
    assert_eq!(first.payload().len(), 6);
    assert_eq!(
        Frame::parse(&joined[first.header().wire_len()..])?
            .ok_or(Error::Payload)?
            .header()
            .kind(),
        Kind::Unnumbered(Function::StartActivation)
    );
    let mut maximum = vec![0; MAX_FRAME_BYTES];
    maximum[..6].copy_from_slice(&[0x68, 253, 0, 0, 0, 0]);
    assert_eq!(
        Frame::parse(&maximum)?
            .ok_or(Error::Payload)?
            .header()
            .wire_len(),
        MAX_FRAME_BYTES
    );
    assert!(matches!(
        Frame::parse(&[0x68, 254]),
        Err(Error::Length(254))
    ));
    assert!(matches!(Frame::parse(&[0x68, 3]), Err(Error::Length(3))));
    assert!(matches!(Frame::parse(&[0x67]), Err(Error::Start(0x67))));
    Ok(())
}

/// Invalid reserved bits, function combinations and missing/extra ASDUs never become success.
#[test]
fn malformed_control_and_payload_are_precise_failures() {
    for control in [
        [0, 0, 1, 0],
        [5, 0, 0, 0],
        [1, 1, 0, 0],
        [1, 0, 1, 0],
        [3, 0, 0, 0],
        [15, 0, 0, 0],
        [7, 1, 0, 0],
        [7, 0, 0, 1],
    ] {
        let length = if control[0] & 1 == 0 { 10 } else { 4 };
        assert_eq!(
            Header::try_from([0x68, length, control[0], control[1], control[2], control[3]]),
            Err(Error::Control)
        );
    }
    for header in [
        [0x68, 4, 0, 0, 0, 0],
        [0x68, 9, 0, 0, 0, 0],
        [0x68, 10, 1, 0, 0, 0],
        [0x68, 10, 7, 0, 0, 0],
    ] {
        assert_eq!(Header::try_from(header), Err(Error::Payload));
    }
}
