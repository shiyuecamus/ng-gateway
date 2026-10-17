use ng_proto_s7::{
    error::Error,
    transport::{Boundary, Packet, Tpdu, MAX_TPDU_BYTES},
    tsap::Tsap,
};

#[test]
fn only_stream_prefixes_need_more_and_complete_lengths_are_exact() -> Result<(), Error> {
    let wire = [3, 0, 0, 10, 2, 0xf0, 0x80, 0x32, 1, 0];
    for prefix in 0..wire.len() {
        assert!(matches!(
            Boundary::inspect(&wire[..prefix], MAX_TPDU_BYTES)?,
            Boundary::More { .. }
        ));
    }
    assert_eq!(
        Boundary::inspect(&wire, MAX_TPDU_BYTES)?,
        Boundary::Complete { bytes: 10 }
    );
    for invalid in [
        &[3, 0, 0, 4][..],
        &[2, 0, 0, 7, 2, 0xf0, 0x80][..],
        &[3, 0, 0, 7, 1, 0xf0, 0x80][..],
        &[3, 0, 0, 7, 9, 0xf0, 0x80][..],
        &[3, 0, 0, 7, 2, 0xf0, 0x80, 0][..],
    ] {
        assert!(Packet::decode(invalid, MAX_TPDU_BYTES).is_err());
    }
    assert!(matches!(
        Boundary::inspect(&wire[..4], 5),
        Err(Error::Capacity { .. })
    ));
    Ok(())
}

#[test]
fn class0_dt_ignored_bits_cannot_change_eot_or_payload() -> Result<(), Error> {
    // RFC1006 section6 requires input credit and non-EOT TPDU-NR bits to be ignored.
    for credit in 0..=15 {
        for sequence in 0..=127 {
            for end in [false, true] {
                let wire = [
                    3,
                    0,
                    0,
                    9,
                    2,
                    0xf0 | credit,
                    sequence | if end { 0x80 } else { 0 },
                    0x32,
                    3,
                ];
                assert_eq!(
                    Packet::decode(&wire, MAX_TPDU_BYTES)?.tpdu,
                    Tpdu::Data {
                        end,
                        payload: &[0x32, 3],
                    }
                );
            }
        }
    }
    Ok(())
}

#[test]
fn connection_parameter_presence_limits_and_duplicates_are_not_fabricated() -> Result<(), Error> {
    let no_parameters = [3, 0, 0, 11, 6, 0xd0, 0, 1, 0, 0, 0];
    let Tpdu::Confirm(confirmation) = Packet::decode(&no_parameters, MAX_TPDU_BYTES)?.tpdu else {
        return Err(Error::Field {
            field: "fixture CC",
            value: 0,
        });
    };
    assert_eq!(confirmation.parameters.maximum_tpdu(), 65_531);
    assert_eq!(confirmation.parameters.size_exponent(), None);
    assert_eq!(confirmation.parameters.source(), None);
    assert_eq!(confirmation.parameters.destination(), None);
    for params in [
        &[0xc0, 1, 6][..],
        &[0xc0, 0][..],
        &[0xc0, 1, 10, 0xc0, 1, 10][..],
        &[0xc1, 2, 1][..],
        &[0xc1, 0][..],
    ] {
        let mut wire = no_parameters.to_vec();
        wire.extend_from_slice(params);
        wire[3] = u8::try_from(wire.len()).map_err(|_| Error::Tsap)?;
        wire[4] += u8::try_from(params.len()).map_err(|_| Error::Tsap)?;
        assert!(Packet::decode(&wire, MAX_TPDU_BYTES).is_err());
    }
    Ok(())
}

#[test]
fn all_station_endpoints_keep_the_exact_three_and_five_bit_fields() -> Result<(), Error> {
    for rack in 0..=7 {
        for slot in 0..=31 {
            let tsap = Tsap::station(3, rack, slot)?;
            assert_eq!(
                u16::from(tsap),
                0x0300 + u16::from(rack) * 32 + u16::from(slot)
            );
            assert_eq!(tsap.to_string().parse::<Tsap>()?, tsap);
        }
    }
    assert!(Tsap::station(3, 8, 0).is_err());
    assert!(Tsap::station(3, 0, 32).is_err());
    assert_eq!("0x0302".parse::<Tsap>()?, "770".parse::<Tsap>()?);
    assert_eq!("03:02".parse::<Tsap>()?, Tsap::from(0x0302));
    for invalid in ["bad", "03:100", "-1", "0x10000", "1:2:3"] {
        assert_eq!(invalid.parse::<Tsap>(), Err(Error::Tsap));
    }
    Ok(())
}
