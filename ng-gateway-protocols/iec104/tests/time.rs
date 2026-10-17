use ng_proto_iec104::time::{Error, Fields, Full, Partial, Source};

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
