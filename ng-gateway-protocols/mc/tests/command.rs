//! Vendor request vectors and native transfer-footprint qualification.

use ng_proto_mc::{
    command::{pack_bits, validate_bits, Access, Batch, LongTimer},
    device::{Address, Addressing},
    frame::{Format, Route},
};
use std::error::Error;

type TestResult = Result<(), Box<dyn Error>>;
fn route() -> Route {
    Route {
        network: 0,
        pc: 0xff,
        module_io: 0x03ff,
        station: 0,
    }
}

#[test]
fn long_device_request_words_and_original_system_fields_are_not_native_value_sizes() -> TestResult {
    let timer = Batch {
        address: "LTN4294967295".parse()?,
        addressing: Addressing::Extended,
        access: Access::Words,
        points: 4,
    };
    assert!(timer.validate(Format::ThreeE, false).is_ok());
    assert_eq!(timer.payload_bytes(), 8);
    assert!(Batch { points: 2, ..timer }
        .validate(Format::ThreeE, false)
        .is_err());
    assert!(timer.validate(Format::ThreeE, true).is_err());
    assert!(Batch { points: 8, ..timer }
        .validate(Format::ThreeE, false)
        .is_err());
    let counter = Batch {
        address: "LCN4294967295".parse()?,
        points: 2,
        ..timer
    };
    assert!(counter.validate(Format::ThreeE, false).is_ok());
    assert!(counter.validate(Format::ThreeE, true).is_ok());
    assert!(Batch {
        points: 1,
        ..counter
    }
    .validate(Format::ThreeE, false)
    .is_err());
    let record = LongTimer::try_from(&[0x78, 0x56, 0x34, 0x12, 0x03, 0xfc, 0xef, 0xbe][..])?;
    assert_eq!(
        record,
        LongTimer {
            current: 0x12345678,
            status: 0xfc03,
            system: 0xbeef
        }
    );
    assert!(LongTimer::try_from(&[0; 7][..]).is_err());
    assert!(LongTimer::try_from(&[0; 9][..]).is_err());
    Ok(())
}

#[test]
fn legacy_read_and_256_point_count_are_the_original_one_byte_count_and_reserved_zero() -> TestResult
{
    let batch = Batch {
        address: "M100".parse()?,
        addressing: Addressing::Legacy,
        access: Access::Bits,
        points: 12,
    };
    let expected = batch.expectation(Format::OneE, route(), None, false)?;
    let raw = batch.encode(expected, 10, None, 64)?;
    assert_eq!(&raw[..], &[0, 0xff, 10, 0, 100, 0, 0, 0, 0x20, 0x4d, 12, 0]);
    let maximum = Batch {
        points: 256,
        ..batch
    };
    let expected = maximum.expectation(Format::OneE, route(), None, false)?;
    assert_eq!(&maximum.encode(expected, 10, None, 1024)?[10..12], &[0, 0]);
    assert!(Batch {
        points: 257,
        ..batch
    }
    .expectation(Format::OneE, route(), None, false)
    .is_err());
    Ok(())
}

#[test]
fn standard_and_extended_device_schemas_keep_command_subcommand_and_address_width() -> TestResult {
    let standard = Batch {
        address: "D100".parse()?,
        addressing: Addressing::Standard,
        access: Access::Words,
        points: 2,
    };
    let expected = standard.expectation(Format::ThreeE, route(), None, false)?;
    assert_eq!(
        &standard.encode(expected, 10, None, 64)?[11..],
        &[1, 4, 0, 0, 100, 0, 0, 0xa8, 2, 0]
    );
    let extended = Batch {
        addressing: Addressing::Extended,
        ..standard
    };
    let expected = extended.expectation(Format::FourE, route(), Some(0x1234), false)?;
    assert_eq!(
        &extended.encode(expected, 10, None, 64)?[15..],
        &[1, 4, 2, 0, 100, 0, 0, 0, 0xa8, 0, 2, 0]
    );
    let expected = standard.expectation(Format::ThreeE, route(), None, true)?;
    assert!(standard.encode(expected, 10, Some(&[1, 0]), 64).is_err());
    assert_eq!(
        &standard.encode(expected, 10, Some(&[1, 0, 2, 0]), 64)?[11..15],
        &[1, 0x14, 0, 0]
    );
    Ok(())
}

#[test]
fn actual_bit_word_span_and_bit_nibbles_cannot_be_conflated() -> TestResult {
    let raw = pack_bits(&[true, false, true])?;
    assert_eq!(&raw[..], &[0x10, 0x10]);
    validate_bits(&raw, 3)?;
    assert!(validate_bits(&[0x11, 0x11], 3).is_err());
    assert!(validate_bits(&[0x20], 2).is_err());
    let batch = Batch {
        address: "M16777200".parse()?,
        addressing: Addressing::Standard,
        access: Access::Words,
        points: 1,
    };
    assert!(batch.validate(Format::ThreeE, false).is_ok());
    assert!(Batch {
        address: "M16777201".parse()?,
        ..batch
    }
    .validate(Format::ThreeE, false)
    .is_err());
    let word = Batch {
        address: "D0".parse()?,
        access: Access::Bits,
        ..batch
    };
    assert!(word.validate(Format::ThreeE, false).is_err());
    assert!(Batch {
        address: "D0.1".parse::<Address>()?,
        access: Access::Words,
        ..batch
    }
    .validate(Format::ThreeE, true)
    .is_err());
    Ok(())
}
