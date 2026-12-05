use asn1::Limits;
use data::Limits as DataLimits;
use ng_proto_iec61850::{
    asn1::{self, BitStringValue, DecodeBudget},
    mms::data::{self, Data, FloatingPoint},
};
use std::{borrow::Cow, error::Error};

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn equivalent_ber_forms_compare_as_values_and_leave_original_observations_intact() -> TestResult {
    // X.690 (12/1997) 8.6.4: segment boundaries are not abstract bit values;
    // 11.2.1's zero-padding restriction belongs to CER/DER, not general BER.
    let primitive = [0x84, 3, 3, 0, 0x10];
    let constructed = [0xa4, 8, 3, 2, 0, 0, 3, 2, 3, 0x17];
    let mut first = DecodeBudget::new(Limits::default())?;
    let mut second = DecodeBudget::new(Limits::default())?;
    let left = data::decode(&primitive, DataLimits::default(), &mut first)?;
    let right = data::decode(&constructed, DataLimits::default(), &mut second)?;
    assert_ne!(left, right);
    assert!(left.same_value(&right)?);
    let Data::BitString(raw) = right else {
        return Err("wrong bit choice".into());
    };
    assert_eq!(raw.as_bits()?.bytes(), [0, 0x17]);
    // MMS boolean TRUE accepts nonzero BER content without changing its value.
    let mut first = DecodeBudget::new(Limits::default())?;
    let mut second = DecodeBudget::new(Limits::default())?;
    let left = data::decode(&[0x83, 1, 1], DataLimits::default(), &mut first)?;
    let right = data::decode(&[0x83, 1, 0xff], DataLimits::default(), &mut second)?;
    assert!(left.same_value(&right)?);
    Ok(())
}

#[test]
fn nested_choice_length_and_meaningful_bit_changes_are_not_hidden() -> TestResult {
    let borrowed = Data::Structure(vec![
        Data::Array(vec![Data::VisibleString(Cow::Borrowed("state"))]),
        Data::BitString(BitStringValue::new(Cow::Borrowed(&[0, 0x10]), 3)?),
    ]);
    let owned = Data::Structure(vec![
        Data::Array(vec![Data::VisibleString(Cow::Owned(String::from("state")))]),
        Data::BitString(BitStringValue::new(Cow::Owned(vec![0, 0x17]), 3)?),
    ]);
    assert!(borrowed.same_value(&owned)?);
    assert!(!Data::Boolean(true).same_value(&Data::Unsigned(1))?);
    assert!(!Data::Array(vec![Data::Integer(1)])
        .same_value(&Data::Structure(vec![Data::Integer(1)]))?);
    assert!(!Data::VisibleString("state".into()).same_value(&Data::MmsString("state".into()))?);
    let changed = Data::BitString(BitStringValue::new(Cow::Borrowed(&[0, 0x08]), 3)?);
    let earlier = Data::BitString(BitStringValue::new(Cow::Borrowed(&[0, 0x10]), 3)?);
    assert!(!changed.same_value(&earlier)?);
    assert!(!Data::Float(FloatingPoint::Binary32(0))
        .same_value(&Data::Float(FloatingPoint::Binary32(0x80000000)))?);
    assert!(Data::Float(FloatingPoint::Binary32(0x7fc00001))
        .same_value(&Data::Float(FloatingPoint::Binary32(0x7fc00001)))?);
    Ok(())
}
