use ng_proto_iec104::{
    asdu::{Address, Cause, Identifier, Transmission, TypeId, VariableStructure},
    command::{Error as CommandError, Message, Object, OutputMode, Request, Single, Value},
    time::{Error, Fields, Full, Partial, Source},
};
use std::error::Error as StdError;

/// Every source octet survives decoding; invalid/substituted/SU never supply a UTC offset.
#[test]
fn exact_binary_time_fields_preserve_flags_and_invalid_calendar_evidence() -> Result<(), Error> {
    let bytes = [0xd2, 0x04, 0xd2, 0x83, 0x25, 6, 26];
    let full = Full::try_from(bytes.as_slice())?;
    let fields = full.fields();
    assert_eq!(fields.milliseconds, 1234);
    assert_eq!(fields.minute, 18);
    assert!(fields.invalid && fields.substituted && fields.summer_time);
    assert!(!full.fields_valid());
    assert_eq!(<[u8; 7]>::from(full), bytes);
    let partial = Partial::try_from(&bytes[..3])?;
    assert!(partial.invalid() && partial.substituted());
    assert_eq!(<[u8; 3]>::from(partial), [0xd2, 0x04, 0xd2]);
    assert_eq!(
        Source::Partial(partial).full(),
        Err(Error::Required("CP56Time2a"))
    );
    let constructed = Full::try_from(Fields {
        milliseconds: 59_999,
        minute: 59,
        hour: 23,
        day: 31,
        weekday: 7,
        month: 12,
        year: 99,
        invalid: false,
        substituted: true,
        summer_time: false,
    })?;
    assert!(constructed.fields_valid());
    let mut invalid = constructed.fields();
    invalid.year = 100;
    assert_eq!(Full::try_from(invalid), Err(Error::Field("year")));
    assert!(Full::try_from(&[0; 6][..]).is_err());
    Ok(())
}

/// The two-digit wire year cannot establish a century, but impossible days are already invalid.
#[test]
fn impossible_calendar_days_remain_exact_received_facts() {
    for (day, month, year, possible) in [
        (31, 1, 26, true),
        (31, 4, 26, false),
        (30, 4, 26, true),
        (31, 2, 26, false),
        (29, 2, 26, false),
        (28, 2, 26, true),
        (29, 2, 24, true),
        (29, 2, 0, true),
    ] {
        let raw = [0xd2, 4, 18, 3, day, month, year];
        let received = Full::from(raw);
        assert_eq!(<[u8; 7]>::from(received), raw);
        assert_eq!(received.fields_valid(), possible, "{raw:02X?}");
        assert_eq!(
            Full::try_from(received.fields()),
            if possible {
                Ok(received)
            } else {
                Err(Error::Field("day"))
            }
        );
    }
}

/// All time-flag and reserved-bit combinations remain raw facts, independently of validity.
#[test]
fn every_calendar_octet_is_observable_with_independent_field_ranges() {
    for raw in 0..=u8::MAX {
        let partial_wire = [0xd2, 4, raw];
        let partial = Partial::from(partial_wire);
        assert_eq!(<[u8; 3]>::from(partial), partial_wire);
        assert_eq!(partial.milliseconds(), 1234);
        assert_eq!(partial.minute(), raw % 64);
        assert_eq!(partial.invalid(), raw >= 128);
        assert_eq!(partial.substituted(), raw / 64 % 2 == 1);
        assert_eq!(partial.valid(), raw < 128 && raw % 64 < 60);

        for (wire, valid) in [
            ([0xd2, 4, raw, 3, 5, 1, 26], raw < 128 && raw % 64 < 60),
            ([0xd2, 4, 18, raw, 5, 1, 26], raw % 128 < 24),
            ([0xd2, 4, 18, 3, raw, 1, 26], raw % 32 != 0),
            ([0xd2, 4, 18, 3, 5, raw, 26], (1..=12).contains(&raw)),
            ([0xd2, 4, 18, 3, 5, 1, raw], raw <= 99),
        ] {
            let time = Full::from(wire);
            let fields = time.fields();
            assert_eq!(<[u8; 7]>::from(time), wire);
            assert_eq!(time.fields_valid(), valid, "{wire:02X?}");
            assert_eq!(fields.minute, wire[2] % 64);
            assert_eq!(fields.invalid, wire[2] >= 128);
            assert_eq!(fields.substituted, wire[2] / 64 % 2 == 1);
            assert_eq!(fields.hour, wire[3] % 32);
            assert_eq!(fields.summer_time, wire[3] >= 128);
            assert_eq!(fields.day, wire[4] % 32);
            assert_eq!(fields.weekday, wire[4] / 32);
            assert_eq!(fields.month, wire[5] % 16);
            assert_eq!(fields.year, wire[6] % 128);
        }
    }
}

/// A preserved malformed timestamp is never admitted to the outgoing clock or command path.
#[test]
fn impossible_calendar_never_enters_a_timed_request() -> Result<(), Box<dyn StdError>> {
    let time = Full::from([0, 0, 0, 0, 31, 2, 26]);
    for (type_id, address, value, timestamp) in [
        (
            TypeId::C_CS_NA_1,
            Address::default(),
            Value::ClockSynchronization(time),
            None,
        ),
        (
            TypeId::C_SC_TA_1,
            Address::from([7, 0, 1]),
            Value::Single(Single::new(true, false, OutputMode::DeviceDefault)),
            Some(time),
        ),
    ] {
        let message = Message::try_from((
            Identifier {
                type_id,
                variable: VariableStructure::try_from((false, 1))?,
                transmission: Transmission {
                    cause: Cause::Activation,
                    test: false,
                    negative: false,
                },
                originator: 9,
                common_address: 0x1234,
            },
            Object {
                address,
                value,
                time: timestamp,
            },
        ))?;
        let mut output = [0xa5; 32];
        let encoded = Request::try_from(message)
            .and_then(|request| Message::from(request).write(&mut output));
        assert!(
            matches!(encoded, Err(CommandError::Time)),
            "{type_id:?}: {encoded:?}"
        );
        assert_eq!(output, [0xa5; 32]);
    }
    Ok(())
}
