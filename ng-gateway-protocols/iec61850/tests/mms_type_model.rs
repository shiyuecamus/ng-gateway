use asn1::Limits as Asn1Limits;
use data::Limits as DataLimits;
use ng_proto_iec61850::{
    asn1::{self, BitStringValue, DecodeBudget, ObjectIdentifier},
    ber::EncodeLimits,
    error::ProtocolError,
    mms::{
        codec::{ObjectName, TypeComponent, TypeSpecification},
        data::{self, BinaryTime, Data, FloatingPoint},
        model::{Limits, Shape, Step},
    },
};
use std::{borrow::Cow, error::Error};

type TestResult = Result<(), Box<dyn Error>>;

fn limits() -> Limits {
    Limits {
        max_depth: 16,
        max_array_elements: 4096,
        max_bytes: 1024 * 1024,
    }
}

#[test]
fn schema_selection_keeps_nested_array_positions_and_checks_unselected_siblings() -> TestResult {
    let spec = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("samples".into()),
            specification: TypeSpecification::Array {
                packed: false,
                elements: 2,
                element: Box::new(TypeSpecification::Structure {
                    packed: false,
                    components: vec![
                        TypeComponent {
                            name: Some("value".into()),
                            specification: TypeSpecification::Integer(128),
                        },
                        TypeComponent {
                            name: None,
                            specification: TypeSpecification::Boolean,
                        },
                    ],
                }),
            },
        }],
    };
    let shape = Shape::compile(&spec, limits(), &mut 0)?;
    let (cursor, selected) = shape.path(
        [
            Step::Component("samples"),
            Step::Index(1),
            Step::Component("value"),
        ]
        .into_iter(),
    )?;
    assert_eq!(cursor, [0, 1, 0]);
    assert!(matches!(selected, Shape::Signed(128)));
    assert_eq!(shape.at(&cursor)?, selected);
    assert!(shape
        .path([Step::Component("samples"), Step::Index(2)].into_iter())
        .is_err());
    let good = Data::Structure(vec![Data::Array(vec![
        Data::Structure(vec![Data::Integer(i128::MIN), Data::Boolean(true)]),
        Data::Structure(vec![Data::Integer(i128::MAX), Data::Boolean(false)]),
    ])]);
    shape.validate(&good)?;
    let bad = Data::Structure(vec![Data::Array(vec![
        Data::Structure(vec![Data::Integer(0), Data::Unsigned(1)]),
        Data::Structure(vec![Data::Integer(i128::MAX), Data::Boolean(false)]),
    ])]);
    assert!(matches!(
        shape.validate(&bad),
        Err(ProtocolError::InvalidSchema {
            layer: "MMS value model",
            ..
        })
    ));
    assert!(shape.validate(&Data::Array(vec![])).is_err());
    Ok(())
}

#[test]
fn cumulative_model_budget_and_unsupported_named_packed_or_invalid_widths_fail_closed() -> TestResult
{
    let mut used = 0;
    let one = Shape::compile(&TypeSpecification::Boolean, limits(), &mut used)?;
    assert_eq!(one, Shape::Boolean);
    let bounded = Limits {
        max_bytes: used,
        ..limits()
    };
    assert!(matches!(
        Shape::compile(&TypeSpecification::Boolean, bounded, &mut used),
        Err(ProtocolError::LimitExceeded {
            resource: "MMS type model bytes",
            ..
        })
    ));
    for spec in [
        TypeSpecification::Integer(0),
        TypeSpecification::Unsigned(129),
        TypeSpecification::Named(ObjectName::Vmd("missing".into())),
        TypeSpecification::Array {
            packed: true,
            elements: 2,
            element: Box::new(TypeSpecification::Boolean),
        },
    ] {
        assert!(Shape::compile(&spec, limits(), &mut 0).is_err());
    }
    let duplicate = TypeSpecification::Structure {
        packed: false,
        components: vec![
            TypeComponent {
                name: Some("value".into()),
                specification: TypeSpecification::Boolean,
            },
            TypeComponent {
                name: Some("value".into()),
                specification: TypeSpecification::Boolean,
            },
        ],
    };
    assert!(Shape::compile(&duplicate, limits(), &mut 0).is_err());
    assert!(Shape::compile(
        &TypeSpecification::Boolean,
        Limits {
            max_depth: 65,
            ..limits()
        },
        &mut 0
    )
    .is_err());
    Ok(())
}

#[test]
fn supported_utf8_string_model_counts_scalars_and_sizes_primitive_wire_encoding() -> TestResult {
    // ITU X.680 (07/2002) 47.5.4 measures character strings in characters.
    let shape = Shape::compile(&TypeSpecification::MmsString(2), limits(), &mut 0)?;
    for text in ["电流", "𝄞𝄞", "e\u{301}"] {
        let value = Data::MmsString(Cow::Borrowed(text));
        shape.validate(&value)?;
        let mut budget = DecodeBudget::new(Asn1Limits::default())?;
        let encoded = data::encode(
            &value,
            DataLimits::default(),
            EncodeLimits::default(),
            &mut budget,
        )?;
        assert!(
            encoded.len()
                <= shape
                    .maximum_primitive_data_bytes()
                    .ok_or("missing bounded string estimate")?
        );
    }
    assert!(shape.validate(&Data::MmsString("电".into())).is_err());
    assert!(shape.validate(&Data::MmsString("电流量".into())).is_err());
    let variable = Shape::compile(&TypeSpecification::MmsString(-2), limits(), &mut 0)?;
    variable.validate(&Data::MmsString("𝄞".into()))?;
    variable.validate(&Data::MmsString("".into()))?;
    assert!(variable
        .validate(&Data::MmsString("三个字".into()))
        .is_err());
    assert!(Shape::Visible(-8)
        .validate(&Data::VisibleString("电".into()))
        .is_err());
    Ok(())
}

#[test]
fn no_fake_oid_bound_is_used_for_a_root_or_an_aggregate_sibling() -> TestResult {
    let mut bytes = vec![1; 512];
    bytes[0] = 42;
    let value = Data::ObjectIdentifier(ObjectIdentifier::new(&bytes)?);
    let shape = Shape::compile(&TypeSpecification::ObjectIdentifier, limits(), &mut 0)?;
    shape.validate(&value)?;
    assert_eq!(shape.maximum_primitive_data_bytes(), None);
    let mut budget = DecodeBudget::new(Asn1Limits::default())?;
    let encoded = data::encode(
        &value,
        DataLimits {
            max_oid_bytes: 512,
            ..DataLimits::default()
        },
        EncodeLimits::default(),
        &mut budget,
    )?;
    assert!(encoded.len() > 128);
    let aggregate = Shape::Structure(vec![(Some("value".into()), Shape::Boolean), (None, shape)]);
    assert_eq!(aggregate.maximum_primitive_data_bytes(), None);
    aggregate.validate(&Data::Structure(vec![Data::Boolean(true), value]))?;
    Ok(())
}

#[test]
fn scalar_kinds_widths_lengths_and_raw_float_patterns_remain_exact() -> TestResult {
    Shape::Signed(13).validate(&Data::Integer(-4096))?;
    Shape::Signed(13).validate(&Data::Integer(4095))?;
    assert!(Shape::Signed(13).validate(&Data::Integer(4096)).is_err());
    Shape::Unsigned(128).validate(&Data::Unsigned(u128::MAX))?;
    for shape in [Shape::Signed(0), Shape::Unsigned(0), Shape::Signed(255)] {
        assert!(shape.validate(&Data::Integer(0)).is_err());
    }
    assert!(Shape::Unsigned(8).validate(&Data::Integer(1)).is_err());
    let bits = BitStringValue::new(Cow::Borrowed(&[0, 0x10]), 3)?;
    Shape::Bits(13).validate(&Data::BitString(bits))?;
    assert!(Shape::Bits(12)
        .validate(&Data::BitString(BitStringValue::new(
            Cow::Borrowed(&[0, 0x10]),
            3
        )?))
        .is_err());
    Shape::Float32.validate(&Data::Float(FloatingPoint::Binary32(0x7fc00001)))?;
    assert!(Shape::Float64
        .validate(&Data::Float(FloatingPoint::Binary32(0)))
        .is_err());
    Shape::BinaryTime(true).validate(&Data::BinaryTime(BinaryTime::TimeAndDate([0; 6])))?;
    assert!(Shape::BinaryTime(false)
        .validate(&Data::BinaryTime(BinaryTime::TimeAndDate([0; 6])))
        .is_err());
    Ok(())
}
