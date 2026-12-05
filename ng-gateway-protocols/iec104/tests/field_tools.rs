//! Generated conversions must retain exact unknown values and validated request boundaries.
use ng_proto_iec104::{
    asdu::{Cause, Error as AsduError, TypeId, VariableStructure},
    command::{
        CounterQualifier, Error as CommandError, Freeze, OutputMode, StepDirection, SwitchState,
    },
    information::{DoubleState, Error as InformationError},
};
use std::error::Error as StdError;

/// The closed enum valid sets are independent of the derive; every error retains its raw field.
#[test]
fn all_primitive_enum_conversions_preserve_assigned_and_unknown_octets() {
    for raw in u8::MIN..=u8::MAX {
        let assigned = matches!(raw, 1..=21 | 30..=41 | 45..=51 | 58..=64 | 70
            | 81..=87 | 90..=95 | 100..=107 | 110..=113 | 120..=127);
        match TypeId::try_from(raw) {
            Ok(value) => {
                assert!(assigned);
                assert_eq!(u8::from(value), raw);
            }
            Err(error) => {
                assert!(!assigned);
                assert_eq!(error, AsduError::TypeId(raw));
            }
        }
        let assigned = matches!(raw, 1..=16 | 20..=41 | 44..=47);
        match Cause::try_from(raw) {
            Ok(value) => {
                assert!(assigned);
                assert_eq!(u8::from(value), raw);
            }
            Err(error) => {
                assert!(!assigned);
                assert_eq!(error, AsduError::Cause(raw));
            }
        }
        match DoubleState::try_from(raw) {
            Ok(value) => {
                assert!(raw < 4);
                assert_eq!(u8::from(value), raw);
            }
            Err(error) => {
                assert!(raw >= 4);
                assert_eq!(error, InformationError::DoubleState(raw));
            }
        }
        match OutputMode::try_from(raw) {
            Ok(value) => {
                assert!(raw < 4);
                assert_eq!(u8::from(value), raw);
            }
            Err(error) => {
                assert!(raw >= 4);
                assert_eq!(
                    error,
                    CommandError::Field {
                        field: "QU",
                        value: raw
                    }
                );
            }
        }
        match SwitchState::try_from(raw) {
            Ok(value) => {
                assert!(matches!(raw, 1 | 2));
                assert_eq!(u8::from(value), raw);
            }
            Err(error) => {
                assert!(!matches!(raw, 1 | 2));
                assert_eq!(
                    error,
                    CommandError::Field {
                        field: "DCS",
                        value: raw
                    }
                );
            }
        }
        match StepDirection::try_from(raw) {
            Ok(value) => {
                assert!(matches!(raw, 1 | 2));
                assert_eq!(u8::from(value), raw);
            }
            Err(error) => {
                assert!(!matches!(raw, 1 | 2));
                assert_eq!(
                    error,
                    CommandError::Field {
                        field: "RCS",
                        value: raw
                    }
                );
            }
        }
    }
}

/// QCC raw fields cannot bypass group admission; all four explicit freeze operations remain distinct.
#[test]
fn raw_field_generation_preserves_counter_and_vsq_admission() -> Result<(), Box<dyn StdError>> {
    for raw in u8::MIN..=u8::MAX {
        let group = raw % 64;
        if (1..=5).contains(&group) {
            let qualifier = CounterQualifier::try_from(raw)?;
            assert_eq!(u8::from(qualifier), raw);
            assert_eq!(qualifier.group(), group);
            let expected = match raw / 64 {
                0 => Freeze::Read,
                1 => Freeze::WithoutReset,
                2 => Freeze::WithReset,
                _ => Freeze::CounterReset,
            };
            assert_eq!(qualifier.freeze(), expected);
        } else {
            assert_eq!(
                CounterQualifier::try_from(raw),
                Err(CommandError::Field {
                    field: "RQT",
                    value: group
                })
            );
        }
        let vsq = VariableStructure::from(raw);
        assert_eq!(vsq.count(), usize::from(raw % 128));
        assert_eq!(vsq.sequence(), raw >= 128);
        assert_eq!(
            u8::from(VariableStructure::try_from((vsq.sequence(), vsq.count()))?),
            raw
        );
    }
    for count in [128, 256, usize::MAX] {
        assert_eq!(
            VariableStructure::try_from((true, count)),
            Err(AsduError::Count(count))
        );
    }
    Ok(())
}
