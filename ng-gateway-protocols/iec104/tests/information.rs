use ng_proto_iec104::information::{Error, StepPosition};

/// Independent wire boundaries cover negative positions and the orthogonal transient flag.
#[test]
fn signed_step_position_preserves_wire_value_and_transient() -> Result<(), Error> {
    for (octet, position, transient) in [
        (0x00, 0, false),
        (0x01, 1, false),
        (0x3f, 63, false),
        (0x40, -64, false),
        (0x7f, -1, false),
        (0x80, 0, true),
        (0xbf, 63, true),
        (0xc0, -64, true),
        (0xff, -1, true),
    ] {
        let value = StepPosition::from(octet);
        assert_eq!(value.position(), position);
        assert_eq!(value.transient(), transient);
        assert_eq!(u8::from(value), octet);
        assert_eq!(StepPosition::new(position, transient)?, value);
    }
    for octet in 0..=u8::MAX {
        let value = StepPosition::from(octet);
        let expected = if octet & 0x40 == 0 {
            i16::from(octet & 0x7f)
        } else {
            i16::from(octet & 0x7f) - 128
        };
        assert_eq!(i16::from(value.position()), expected);
        assert_eq!(
            StepPosition::new(value.position(), value.transient())?,
            value
        );
    }
    for position in [i8::MIN, -65, 64, i8::MAX] {
        for transient in [false, true] {
            assert_eq!(
                StepPosition::new(position, transient),
                Err(Error::StepPosition(position))
            );
        }
    }
    Ok(())
}
