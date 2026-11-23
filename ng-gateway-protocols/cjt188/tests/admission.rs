//! Independent original byte shapes and complete native field/lifecycle invariants.

use bytes::Bytes;
use ng_proto_cjt188::{
    error::Error,
    frame::{Control, Frame, Scan},
    identity::{Address, Di, MeterType, Profile},
    record::{Schema, Value},
    request::{Bus, Read},
    value::{Decimal, State},
};
use std::{
    error::Error as StdError,
    time::{Duration, Instant},
};

fn water() -> Vec<u8> {
    vec![
        0x34, 0x12, 0, 0, 0x2c, 0, 0, 0, 0, 0x2c, 0, 0, 0, 1, 1, 0x26, 0x20, 0, 0,
    ]
}

/// The two standards list the identifier in different notation while the frame starts with DI0.
#[test]
fn standard_editions_use_their_own_printed_di_and_exact_request() -> Result<(), Box<dyn StdError>> {
    let now = Instant::now();
    let address = "00000000000001".parse()?;
    for (profile, bytes) in [
        (Profile::Standard2004, [0x90, 0x1f]),
        (Profile::Standard2018, [0x1f, 0x90]),
    ] {
        let read = Read::new(profile, MeterType::COLD_WATER, address, Di(0x901f))?;
        let mut bus = Bus::new(now, Duration::from_millis(30))?;
        let request = bus.begin(read, now + Duration::from_secs(1), now)?;
        assert_eq!(
            request.as_ref(),
            [0x68, 0x10, 1, 0, 0, 0, 0, 0, 0, 1, 3, bytes[0], bytes[1], 1, 0x2d, 0x16,]
        );
        bus.sent(now)?;
        let mut data = vec![bytes[0], bytes[1], 1];
        data.extend(water());
        let response = Frame {
            meter_type: MeterType::COLD_WATER,
            address,
            control: Control(0x81),
            data: Bytes::from(data),
        };
        assert_eq!(response.data.len(), 0x16);
        assert_eq!(bus.complete(&response, now)?.schema().profile(), profile);
    }
    assert_eq!(
        Profile::YiduWaterV12.identifier_bytes(Di(0x901f)),
        [0x90, 0x1f]
    );
    Ok(())
}

/// Table 13 admits the listed native unit codes without losing raw status or decimal scale.
#[test]
fn standard2004_rejects_other_edition_unit_codes_and_bcd_markers() -> Result<(), Box<dyn StdError>>
{
    let old = Schema::select(Profile::Standard2004, MeterType::COLD_WATER, Di(0x901f))?;
    let new = Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x901f))?;
    let valid = old.decode(Bytes::from(water()))?;
    assert!(matches!(
        valid.field("current_flow").ok_or("missing 2004 current flow")?.state,
        State::Present(Value::Decimal { number: Decimal { mantissa: 1234, decimals: 2 }, unit: Some(unit) })
        if u8::from(unit) == 0x2c
    ));
    let mut only_new = water();
    only_new[4] = 0x2d;
    assert!(matches!(
        old.decode(Bytes::from(only_new.clone())),
        Err(Error::Field {
            field: "CJ/T188-2004 Table 13 unit code",
            value: 0x2d
        })
    ));
    new.decode(Bytes::from(only_new))?;
    for bytes in [[0xff; 5], [0xee; 5], [0, 0, 0, 0xf1, 0x2c]] {
        let mut record = water();
        record[..5].copy_from_slice(&bytes);
        assert!(old.decode(Bytes::from(record.clone())).is_err());
        new.decode(Bytes::from(record))?;
    }
    let mut raw_status = water();
    raw_status[17..].fill(0xff);
    let record = old.decode(Bytes::from(raw_status))?;
    assert!(matches!(
        record
            .field("status")
            .ok_or("missing 2004 raw status")?
            .state,
        State::Present(Value::Status(_))
    ));
    Ok(())
}

#[test]
fn every_complete_field_is_validated_before_projection_and_trailing_bytes_are_rejected(
) -> Result<(), Box<dyn StdError>> {
    let schema = Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x901f))?;
    let mut input = water();
    let record = schema.decode(bytes::Bytes::copy_from_slice(&input))?;
    assert!(matches!(
        record.field("current_flow").ok_or("missing field")?.state,
        State::Present(Value::Decimal {
            number: Decimal {
                mantissa: 1234,
                decimals: 2
            },
            ..
        })
    ));
    input.push(0);
    assert!(schema
        .decode(bytes::Bytes::copy_from_slice(&input))
        .is_err());
    input.pop();
    input[0] = 0xfa;
    assert!(schema
        .decode(bytes::Bytes::copy_from_slice(&input))
        .is_err());
    Ok(())
}

#[test]
fn original_negative_and_whole_field_markers_remain_distinct_from_malformed_bcd(
) -> Result<(), Box<dyn StdError>> {
    let schema = Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x901f))?;
    let mut input = water();
    input[3] = 0xf0;
    let record = schema.decode(bytes::Bytes::copy_from_slice(&input))?;
    assert!(matches!(
        record.field("current_flow").ok_or("missing field")?.state,
        State::Present(Value::Decimal {
            number: Decimal {
                mantissa: -1234,
                ..
            },
            ..
        })
    ));
    input[..5].fill(0xff);
    input[5..10].fill(0xee);
    let record = schema.decode(bytes::Bytes::copy_from_slice(&input))?;
    assert_eq!(
        record.field("current_flow").ok_or("missing field")?.state,
        State::Unsupported
    );
    assert_eq!(
        record
            .field("settlement_flow")
            .ok_or("missing field")?
            .state,
        State::Faulty
    );
    input[4] = 0x2c;
    assert!(schema
        .decode(bytes::Bytes::copy_from_slice(&input))
        .is_err());
    Ok(())
}

#[test]
fn exact_original_2018_family_shapes_and_units_are_qualified_without_sdk_types(
) -> Result<(), Box<dyn StdError>> {
    for (meter, di, size) in [
        (MeterType::COLD_WATER, 0x901f, 19),
        (MeterType::COLD_WATER, 0x911f, 33),
        (MeterType::HEAT, 0x901f, 43),
        (MeterType::HEAT, 0x911f, 59),
    ] {
        assert_eq!(
            Schema::select(Profile::Standard2018, meter, Di(di))?.payload_bytes(),
            size
        );
    }
    let mut input = water();
    input[4] = 0x05;
    assert!(matches!(
        Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x901f))?
            .decode(bytes::Bytes::copy_from_slice(&input)),
        Err(Error::Field {
            field: "unit dimension",
            ..
        })
    ));
    assert!(MeterType::try_from(0xee).is_err());
    assert!(Address::try_from([0xee; 7]).is_err());
    Ok(())
}

#[test]
fn exception_sequence_and_complete_status_preserve_peer_rejection_and_original_bus_quiet_time(
) -> Result<(), Box<dyn StdError>> {
    let now = Instant::now();
    let address = "00000000000001".parse()?;
    let read = Read::new(
        Profile::Standard2018,
        MeterType::COLD_WATER,
        address,
        Di(0x901f),
    )?;
    let mut bus = Bus::new(now, Duration::from_millis(30))?;
    let request = bus.begin(read, now + Duration::from_secs(1), now)?;
    let request = Frame::decode(request)?;
    assert_eq!(request.data.as_ref(), [0x1f, 0x90, 1]);
    bus.sent(now)?;
    let response = Frame {
        meter_type: MeterType::COLD_WATER,
        address,
        control: Control(0xc1),
        data: Bytes::from_static(&[1, 0x34, 0x12]),
    };
    assert!(matches!(
        bus.complete(&response, now),
        Err(Error::Rejected { status: 0x1234 })
    ));
    assert!(bus.begin(read, now + Duration::from_secs(1), now).is_err());
    assert!(bus
        .begin(
            read,
            now + Duration::from_secs(1),
            now + Duration::from_millis(30)
        )
        .is_ok());
    Ok(())
}

#[test]
fn original_serial_wraps_only_under_actual_communication_and_expiry_poison_is_not_reused(
) -> Result<(), Box<dyn StdError>> {
    let start = Instant::now();
    let address = "00000000000001".parse()?;
    let read = Read::new(
        Profile::Standard2018,
        MeterType::COLD_WATER,
        address,
        Di(0x901f),
    )?;
    let mut bus = Bus::new(start, Duration::from_millis(30))?;
    for index in 0..260 {
        let now = start + Duration::from_millis(index * 30);
        let frame = Frame::decode(bus.begin(read, now + Duration::from_secs(1), now)?)?;
        let serial = ((index + 1) % 256) as u8;
        assert_eq!(frame.data[2], serial);
        bus.sent(now)?;
        let mut data = vec![0x1f, 0x90, serial];
        data.extend_from_slice(&water());
        bus.complete(
            &Frame {
                meter_type: MeterType::COLD_WATER,
                address,
                control: Control(0x81),
                data: Bytes::from(data),
            },
            now,
        )?;
    }
    let now = start + Duration::from_secs(10);
    bus.begin(read, now + Duration::from_millis(1), now)?;
    assert!(matches!(
        bus.sent(now + Duration::from_millis(1)),
        Err(Error::Deadline)
    ));
    assert!(bus.begin(read, now + Duration::from_secs(1), now).is_err());
    Ok(())
}

#[test]
fn complete_frame_splits_checksum_and_trailing_objects_have_bounded_original_ownership(
) -> Result<(), Box<dyn StdError>> {
    let frame = Frame {
        meter_type: MeterType::COLD_WATER,
        address: "00000000000001".parse()?,
        control: Control(1),
        data: Bytes::from_static(&[0x1f, 0x90, 1]),
    };
    let raw = frame.encode()?;
    for split in 0..raw.len() {
        assert_eq!(Scan::inspect(&raw[..split]), Scan::More { discard: 0 });
    }
    let mut stream = vec![0xfe, 0xfe];
    stream.extend_from_slice(&raw);
    stream.extend_from_slice(&raw);
    assert_eq!(
        Scan::inspect(&stream),
        Scan::Complete {
            discard: 2,
            bytes: raw.len()
        }
    );
    assert!(Frame::decode(Bytes::from(stream)).is_err());
    assert_eq!(Frame::decode(raw)?, frame);
    Ok(())
}

#[test]
fn complete_original_2018_record_matrix_is_not_the_legacy_shared_length_guess(
) -> Result<(), Box<dyn StdError>> {
    for (meter, di, size) in [
        (MeterType::COLD_WATER, 0xd120, 5),
        (MeterType::GAS, 0xd12b, 5),
        (MeterType::HEAT, 0xd120, 5),
        (MeterType::HEAT, 0xd200, 15),
        (MeterType::COLD_WATER, 0xd2ff, 5),
        (MeterType::COLD_WATER, 0xd300, 23),
        (MeterType::GAS, 0xd3ff, 23),
        (MeterType::COLD_WATER, 0xd400, 23),
        (MeterType::HEAT, 0xd300, 44),
        (MeterType::HEAT, 0xd4ff, 44),
        (MeterType::COLD_WATER, 0x8102, 15),
        (MeterType::COLD_WATER, 0x8103, 1),
        (MeterType::HEAT, 0x8104, 1),
        (MeterType::GAS, 0x8105, 15),
    ] {
        let schema = Schema::select(Profile::Standard2018, meter, Di(di))?;
        let record = schema.decode(Bytes::from(vec![0xff; size]))?;
        assert_eq!(record.fields().len(), schema.fields().len());
        assert!(schema.decode(Bytes::from(vec![0xff; size - 1])).is_err());
        assert!(schema.decode(Bytes::from(vec![0xff; size + 1])).is_err());
    }
    assert!(Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0xd12c)).is_err());
    assert!(
        Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x907f)).is_err(),
        "legacy fabricated clock-only schema must not escape admission"
    );
    Ok(())
}

#[test]
fn manufacturer_original_golden_response_retains_reserved_zero_fields_without_fabricating_measurements(
) -> Result<(), Box<dyn StdError>> {
    // Yidu V1.2 section 3.1, original complete response (35 bytes, checksum 48H).
    let raw = Bytes::from_static(&[
        0x68, 0x10, 1, 0, 0, 5, 8, 0, 0, 0x81, 0x16, 0x90, 0x1f, 0, 0, 0x23, 1, 0, 0x2c, 0, 0, 0,
        0, 0x2c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x48, 0x16,
    ]);
    let frame = Frame::decode(raw)?;
    let schema = Schema::select(Profile::YiduWaterV12, frame.meter_type, Di(0x901f))?;
    let record = schema.decode(frame.data.slice(3..))?;
    assert!(matches!(
        record.field("current_flow").ok_or("no current")?.state,
        State::Present(Value::Decimal {
            number: Decimal {
                mantissa: 12300,
                decimals: 2
            },
            ..
        })
    ));
    let reserved = record.field("datetime").ok_or("no time")?;
    assert_eq!(reserved.state, State::Unsupported);
    assert_eq!(reserved.raw.as_ref(), &[0; 7]);
    assert_eq!(
        record
            .field("settlement_flow")
            .ok_or("no settlement")?
            .state,
        State::Unsupported
    );
    assert!(
        Schema::select(Profile::Standard2018, frame.meter_type, Di(0x901f))?
            .decode(frame.data.slice(3..))
            .is_err()
    );
    Ok(())
}

#[test]
fn original_financial_values_binary_purchase_serial_and_full_vendor_status_are_not_float_or_bcd_guesses(
) -> Result<(), Box<dyn StdError>> {
    let schema = Schema::select(Profile::Standard2018, MeterType::COLD_WATER, Di(0x8105))?;
    let raw = Bytes::from_static(&[
        0xff, 0x78, 0x56, 0x34, 0x12, 0x99, 0x99, 0x99, 0x99, 0x34, 0x12, 0, 0xf0, 0xff, 0xff,
    ]);
    let record = schema.decode(raw)?;
    assert_eq!(
        record.field("purchase_seq").ok_or("no serial")?.state,
        State::Present(Value::Octet(255))
    );
    assert_eq!(
        record.field("status").ok_or("no ST")?.state,
        State::Present(Value::Status(ng_proto_cjt188::value::Status(65535)))
    );
    let State::Present(Value::Money(amount)) =
        record.field("this_purchase").ok_or("no money")?.state
    else {
        return Err("no exact money".into());
    };
    assert_eq!(amount.to_string(), "123456.78");
    let State::Present(Value::Money(amount)) = record
        .field("remaining_amount")
        .ok_or("no remaining")?
        .state
    else {
        return Err("no signed money".into());
    };
    assert_eq!(amount.to_string(), "-12.34");
    Ok(())
}

#[test]
fn manufacturer_reserved_quantity_requires_its_original_unit_even_when_value_is_unavailable(
) -> Result<(), Box<dyn StdError>> {
    let schema = Schema::select(Profile::YiduWaterV12, MeterType::COLD_WATER, Di(0x901f))?;
    let mut payload = vec![0; 19];
    payload[4] = 0x2c;
    payload[9] = 0x2c;
    schema.decode(Bytes::copy_from_slice(&payload))?;
    payload[9] = 0;
    assert!(
        schema.decode(Bytes::from(payload)).is_err(),
        "a reserved zero must not hide an unqualified unit byte"
    );
    Ok(())
}

#[test]
fn table10_timed_freeze_1a_includes_di_ser_and_complete_23_byte_fields(
) -> Result<(), Box<dyn StdError>> {
    // Printed page 11, table 10; field widths and fixed units are table 19 on page 15.
    let payload = vec![
        0x05, 0x04, 0x03, 0x02, 0x01, 0x26, 0x20, 0x34, 0x12, 0, 0, 0x2c, 0x78, 0x56, 0, 0, 0x35,
        0, 0x25, 0, 0x32, 0x01, 0x01,
    ];
    let address = "00000000000001".parse::<Address>()?;
    let now = Instant::now();
    for meter in [0x10, 0x19, 0x30, 0x39, 0x40, 0x49] {
        let meter = MeterType::try_from(meter)?;
        for di in [0xd300, 0xd3ff, 0xd400, 0xd4ff] {
            let read = Read::new(Profile::Standard2018, meter, address, Di(di))?;
            assert_eq!(read.schema().payload_bytes(), 23);
            let mut owner = Bus::new(now, Duration::from_millis(30))?;
            let request = owner.begin(read, now + Duration::from_secs(1), now)?;
            owner.sent(now)?;
            let request = Frame::decode(request)?;
            let mut data = vec![di as u8, (di >> 8) as u8, request.data[2]];
            data.extend_from_slice(&payload);
            let frame = Frame {
                meter_type: meter,
                address,
                control: Control(0x81),
                data: Bytes::from(data),
            };
            assert_eq!(frame.data.len(), 0x1a);
            assert_eq!(frame.encode()?[10], 0x1a);
            let record = owner.complete(&frame, now)?;
            assert_eq!(record.fields().len(), 5);
            assert!(matches!(
                record
                    .field("cumulative_flow")
                    .ok_or("missing cumulative flow")?
                    .state,
                State::Present(Value::Decimal {
                    number: Decimal {
                        mantissa: 1234,
                        decimals: 2
                    },
                    ..
                })
            ));
            assert!(matches!(
                record.field("flow_rate").ok_or("missing flow rate")?.state,
                State::Present(Value::Decimal {
                    number: Decimal {
                        mantissa: 5678,
                        decimals: 4
                    },
                    ..
                })
            ));
            assert!(matches!(
                record
                    .field("temperature")
                    .ok_or("missing temperature")?
                    .state,
                State::Present(Value::Decimal {
                    number: Decimal {
                        mantissa: 2500,
                        decimals: 2
                    },
                    unit: None
                })
            ));
            assert!(matches!(
                record.field("pressure").ok_or("missing pressure")?.state,
                State::Present(Value::Decimal {
                    number: Decimal {
                        mantissa: 10132,
                        decimals: 2
                    },
                    unit: None
                })
            ));
            for bad in [
                payload[..17].to_vec(),
                payload[..22].to_vec(),
                [payload.as_slice(), &[0]].concat(),
            ] {
                assert!(read.schema().decode(Bytes::from(bad)).is_err());
            }
            let mut malformed = payload.clone();
            malformed[7] = 0xfa;
            assert!(read.schema().decode(Bytes::from(malformed)).is_err());
            let mut bad_date = payload.clone();
            bad_date[4] = 0x13;
            assert!(read.schema().decode(Bytes::from(bad_date)).is_err());
        }
    }
    assert!(Schema::select(Profile::Standard2004, MeterType::COLD_WATER, Di(0xd300)).is_err());
    assert!(Schema::select(Profile::YiduWaterV12, MeterType::COLD_WATER, Di(0xd300)).is_err());
    Ok(())
}
