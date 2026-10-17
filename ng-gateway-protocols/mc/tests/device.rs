//! Vendor device tables and legacy alias ownership, independent from driver serialization.

use ng_proto_mc::{
    device::{Address, Addressing, Device, Notation, Unit},
    error::Error,
};
use std::error::Error as StdError;

type TestResult = Result<(), Box<dyn StdError>>;

#[test]
fn native_symbols_and_number_radices_have_one_precise_owner() -> TestResult {
    for (text, device, head, unit) in [
        ("X10", Device::X, 16, Unit::Bit),
        ("D10", Device::D, 10, Unit::Word),
        ("LSTN10", Device::Lstn, 10, Unit::DoubleWord),
        ("LZ10", Device::Lz, 10, Unit::DoubleWord),
        ("ZR1A", Device::Zr, 26, Unit::Word),
        ("s100", Device::S, 100, Unit::Bit),
    ] {
        let address: Address = text.parse()?;
        assert_eq!(address.device, device);
        assert_eq!(address.head, head);
        assert_eq!(address.device.unit(), unit);
    }
    assert_eq!(Device::D.notation(), Notation::Decimal);
    let bit: Address = "D20.15".parse()?;
    assert_eq!(bit.bit, Some(15));
    for bad in [
        "D20.16", "M20.1", "LZ20.1", "D-1", "D+1", "D 10", "未知10", "LSTS", "D10.2.3",
    ] {
        assert!(bad.parse::<Address>().is_err(), "bad {bad}");
    }
    Ok(())
}

#[test]
fn legacy_latch_step_aliases_are_the_actual_m_memory_and_unsupported_devices_are_denied(
) -> TestResult {
    for text in ["M100", "L100", "S100"] {
        let address = text.parse::<Address>()?.qualify(Addressing::Legacy, 1)?;
        assert_eq!(address.device, Device::M);
        assert_eq!(address.device.code(Addressing::Legacy)?, 0x4d20);
    }
    assert_eq!(Device::L.code(Addressing::Standard)?, 0x92);
    assert_eq!(Device::S.code(Addressing::Standard)?, 0x98);
    assert!(matches!(
        Device::Sm.code(Addressing::Legacy),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        Device::Ltn.code(Addressing::Standard),
        Err(Error::Unsupported { .. })
    ));
    assert_eq!(Device::Ltn.code(Addressing::Extended)?, 0x52);
    assert!(Device::Rd.code(Addressing::Standard).is_err());
    assert_eq!(Device::Rd.code(Addressing::Extended)?, 0x2c);
    Ok(())
}

#[test]
fn complete_span_is_checked_in_the_original_schema_width() -> TestResult {
    let last: Address = "D16777215".parse()?;
    assert!(last.qualify(Addressing::Standard, 1).is_ok());
    assert!(last.qualify(Addressing::Standard, 2).is_err());
    assert!("D16777216"
        .parse::<Address>()?
        .qualify(Addressing::Standard, 1)
        .is_err());
    let last: Address = "D4294967295".parse()?;
    assert!(last.qualify(Addressing::Extended, 1).is_ok());
    assert!(last.qualify(Addressing::Extended, 2).is_err());
    assert!(last.qualify(Addressing::Extended, 0).is_err());
    Ok(())
}
