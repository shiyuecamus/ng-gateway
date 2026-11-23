use crate::array::Array;
use crate::{admission::DecodeScope, ContextOwned};
use std::str::FromStr;

use crate::{
    numeric_range::NumericRange,
    status_code::StatusCode,
    variant::{Variant, VariantTypeId},
    ByteString, DataValue, DateTime, DiagnosticInfo, ExpandedNodeId, Guid, LocalizedText, NodeId,
    QualifiedName, TryFromVariant, UAString, VariantScalarTypeId,
};

#[test]
fn ranged_write_validates_cardinality_bounds_and_type_before_mutation() -> Result<(), StatusCode> {
    let range_context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let original = Variant::from(vec![1_i32, 2, 3, 4, 5]);
    let range = NumericRange::try_from(0_u32..=2).expect("valid range fixture");
    for values in [vec![], vec![99], vec![99, 98], vec![99, 98, 97, 96]] {
        assert_eq!(
            original
                .with_range(
                    &range,
                    &Variant::from(values),
                    DecodeScope::new(range_context.allocation_budget())
                )
                .map(|_| ()),
            Err(StatusCode::BadIndexRangeDataMismatch)
        );
        assert_eq!(original, Variant::from(vec![1_i32, 2, 3, 4, 5]));
    }
    for outside in [
        NumericRange::from(5u32),
        NumericRange::try_from(3_u32..=5).expect("valid range fixture"),
    ] {
        assert_eq!(
            original
                .with_range(
                    &outside,
                    &Variant::from(vec![99_i32; 3]),
                    DecodeScope::new(range_context.allocation_budget())
                )
                .map(|_| ()),
            Err(StatusCode::BadIndexRangeNoData)
        );
        assert_eq!(original, Variant::from(vec![1_i32, 2, 3, 4, 5]));
    }
    assert!(NumericRange::try_from(std::ops::RangeInclusive::new(3_u32, 2)).is_err());
    assert_eq!(
        original
            .with_range(
                &range,
                &Variant::from(vec![99_u32; 3]),
                DecodeScope::new(range_context.allocation_budget())
            )
            .map(|_| ()),
        Err(StatusCode::BadTypeMismatch)
    );
    let target = original.with_range(
        &range,
        &Variant::from(vec![99_i32, 98, 97]),
        DecodeScope::new(range_context.allocation_budget()),
    )?;
    assert_eq!(target.as_ref(), &Variant::from(vec![99_i32, 98, 97, 4, 5]));
    assert_eq!(original, Variant::from(vec![1_i32, 2, 3, 4, 5]));
    Ok(())
}

#[test]
fn ranged_matrix_access_keeps_axes_and_exact_write_shape() -> Result<(), StatusCode> {
    let range_context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let original = Variant::try_from(((0_i32..16).collect::<Vec<_>>(), vec![4, 4]))
        .expect("valid four by four matrix fixture");
    let range = NumericRange::from_str("1:2,0:1").expect("valid two-axis range fixture");
    let expected =
        Variant::try_from((vec![4_i32, 5, 8, 9], vec![2, 2])).expect("valid selected matrix");
    assert_eq!(
        original
            .range_of(&range, DecodeScope::new(range_context.allocation_budget()))?
            .as_ref(),
        &expected
    );
    let clipped = NumericRange::from_str("2:7,3:7").expect("valid clipped range");
    assert_eq!(
        original
            .range_of(
                &clipped,
                DecodeScope::new(range_context.allocation_budget())
            )?
            .as_ref(),
        &Variant::try_from((vec![11_i32, 15], vec![2, 1])).expect("valid clipped matrix")
    );
    assert_eq!(
        original
            .range_of(
                &NumericRange::try_from(1_u32..=2).expect("valid range"),
                DecodeScope::new(range_context.allocation_budget())
            )
            .map(|_| ()),
        Err(StatusCode::BadIndexRangeNoData)
    );
    let point = NumericRange::from_str("1,1").expect("valid point");
    assert_eq!(
        original
            .range_of(&point, DecodeScope::new(range_context.allocation_budget()))?
            .as_ref(),
        &Variant::try_from((vec![5_i32], vec![1, 1])).expect("valid one-cell matrix")
    );
    let wrong_shape = Variant::try_from((vec![40_i32, 50, 80, 90], vec![1, 4]))
        .expect("valid differently shaped replacement");
    assert_eq!(
        original
            .with_range(
                &range,
                &wrong_shape,
                DecodeScope::new(range_context.allocation_budget())
            )
            .map(|_| ()),
        Err(StatusCode::BadIndexRangeDataMismatch)
    );
    let outside =
        Variant::try_from((vec![0_i32; 30], vec![6, 5])).expect("valid full requested shape");
    assert_eq!(
        original
            .with_range(
                &clipped,
                &outside,
                DecodeScope::new(range_context.allocation_budget())
            )
            .map(|_| ()),
        Err(StatusCode::BadIndexRangeNoData)
    );
    let replacement =
        Variant::try_from((vec![40_i32, 50, 80, 90], vec![2, 2])).expect("valid exact replacement");
    let target = original.with_range(
        &range,
        &replacement,
        DecodeScope::new(range_context.allocation_budget()),
    )?;
    assert_eq!(
        target.as_ref(),
        &Variant::try_from((
            vec![0_i32, 1, 2, 3, 40, 50, 6, 7, 80, 90, 10, 11, 12, 13, 14, 15],
            vec![4, 4]
        ))
        .expect("valid updated matrix")
    );
    assert_eq!(
        original,
        Variant::try_from(((0_i32..16).collect::<Vec<_>>(), vec![4, 4]))
            .expect("valid original matrix")
    );
    Ok(())
}

#[test]
fn ranged_string_arrays_preserve_unavailable_substrings() -> Result<(), StatusCode> {
    let range_context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let source = Variant::from(vec!["TestString", "Test", "String"]);
    let range = NumericRange::from_str("0:1,7:9").expect("valid substring range");
    assert_eq!(
        source
            .range_of(&range, DecodeScope::new(range_context.allocation_budget()))?
            .as_ref(),
        &Variant::from(vec![UAString::from("ing"), UAString::null()])
    );
    let absent = NumericRange::from_str("0:1,10:15").expect("valid absent substring range");
    assert_eq!(
        source
            .range_of(&absent, DecodeScope::new(range_context.allocation_budget()))
            .map(|_| ()),
        Err(StatusCode::BadIndexRangeNoData)
    );
    Ok(())
}

#[test]
fn is_numeric() {
    assert!(Variant::from(10i8).is_numeric());
    assert!(Variant::from(10u8).is_numeric());
    assert!(Variant::from(10i16).is_numeric());
    assert!(Variant::from(10u16).is_numeric());
    assert!(Variant::from(10i32).is_numeric());
    assert!(Variant::from(10u32).is_numeric());
    assert!(Variant::from(10i64).is_numeric());
    assert!(Variant::from(10u64).is_numeric());
    assert!(Variant::from(10f32).is_numeric());
    assert!(Variant::from(10f64).is_numeric());

    assert!(!Variant::from("foo").is_numeric());
    assert!(!Variant::from(true).is_numeric());
}

#[test]
fn size() {
    // Test that the variant is boxing enough data to keep the stack size down to some manageable
    // amount.
    use std::mem;
    let vsize = mem::size_of::<Variant>();
    println!("Variant size = {vsize}");
    assert!(vsize <= 32);
}

#[test]
fn variant_type_id() {
    use crate::extension_object::ExtensionObject;
    use crate::{
        status_code::StatusCode, ByteString, DateTime, ExpandedNodeId, Guid, LocalizedText, NodeId,
        QualifiedName, UAString, XmlElement,
    };

    let types = [
        (Variant::Empty, VariantTypeId::Empty),
        (
            Variant::from(true),
            VariantTypeId::Scalar(VariantScalarTypeId::Boolean),
        ),
        (
            Variant::from(0i8),
            VariantTypeId::Scalar(VariantScalarTypeId::SByte),
        ),
        (
            Variant::from(0u8),
            VariantTypeId::Scalar(VariantScalarTypeId::Byte),
        ),
        (
            Variant::from(0i16),
            VariantTypeId::Scalar(VariantScalarTypeId::Int16),
        ),
        (
            Variant::from(0u16),
            VariantTypeId::Scalar(VariantScalarTypeId::UInt16),
        ),
        (
            Variant::from(0i32),
            VariantTypeId::Scalar(VariantScalarTypeId::Int32),
        ),
        (
            Variant::from(0u32),
            VariantTypeId::Scalar(VariantScalarTypeId::UInt32),
        ),
        (
            Variant::from(0i64),
            VariantTypeId::Scalar(VariantScalarTypeId::Int64),
        ),
        (
            Variant::from(0u64),
            VariantTypeId::Scalar(VariantScalarTypeId::UInt64),
        ),
        (
            Variant::from(0f32),
            VariantTypeId::Scalar(VariantScalarTypeId::Float),
        ),
        (
            Variant::from(0f64),
            VariantTypeId::Scalar(VariantScalarTypeId::Double),
        ),
        (
            Variant::from(UAString::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::String),
        ),
        (
            Variant::from(ByteString::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::ByteString),
        ),
        (
            Variant::XmlElement(XmlElement::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::XmlElement),
        ),
        (
            Variant::from(StatusCode::Good),
            VariantTypeId::Scalar(VariantScalarTypeId::StatusCode),
        ),
        (
            Variant::from(DateTime::now()),
            VariantTypeId::Scalar(VariantScalarTypeId::DateTime),
        ),
        (
            Variant::from(Guid::new()),
            VariantTypeId::Scalar(VariantScalarTypeId::Guid),
        ),
        (
            Variant::from(NodeId::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::NodeId),
        ),
        (
            Variant::from(ExpandedNodeId::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::ExpandedNodeId),
        ),
        (
            Variant::from(QualifiedName::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::QualifiedName),
        ),
        (
            Variant::from(LocalizedText::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::LocalizedText),
        ),
        (
            Variant::from(ExtensionObject::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::ExtensionObject),
        ),
        (
            Variant::from(DataValue::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::DataValue),
        ),
        (
            Variant::from(vec![Variant::from(32u8)]),
            VariantTypeId::Array(VariantScalarTypeId::Variant, None),
        ),
        (
            Variant::from(DiagnosticInfo::null()),
            VariantTypeId::Scalar(VariantScalarTypeId::DiagnosticInfo),
        ),
        (
            Variant::from(vec![1]),
            VariantTypeId::Array(VariantScalarTypeId::Int32, None),
        ),
    ];
    for t in &types {
        assert_eq!(t.0.type_id(), t.1);
    }
}

#[test]
fn variant_u32_array() {
    let vars = [1u32, 2u32, 3u32];
    let v = Variant::from(&vars[..]);
    assert!(v.is_array());
    assert!(v.is_array_of_type(VariantScalarTypeId::UInt32));

    match v {
        Variant::Array(array) => {
            let values = array.into_values();
            assert_eq!(values.len(), 3);
            for (v, expected) in values.into_iter().zip(vars) {
                assert!(v.is_numeric());
                match v {
                    Variant::UInt32(v) => {
                        assert_eq!(v, expected);
                    }
                    _ => panic!("Not the expected type"),
                }
            }
        }
        _ => panic!("Not an array"),
    }
}

#[test]
fn variant_try_into_u32_array() {
    let vars = [1u32, 2u32, 3u32];
    let v = Variant::from(&vars[..]);
    assert!(v.is_array());
    assert!(v.is_array_of_type(VariantScalarTypeId::UInt32));

    let result = <Vec<u32>>::try_from_variant(v).unwrap();
    assert_eq!(result.len(), 3);
}

#[test]
fn variant_i32_array() {
    let vars = [1, 2, 3];
    let v = Variant::from(&vars[..]);
    assert!(v.is_array());
    assert!(v.is_array_of_type(VariantScalarTypeId::Int32));

    match v {
        Variant::Array(array) => {
            let values = array.into_values();
            assert_eq!(values.len(), 3);
            for (v, expected) in values.into_iter().zip(vars) {
                assert!(v.is_numeric());
                match v {
                    Variant::Int32(v) => {
                        assert_eq!(v, expected);
                    }
                    _ => panic!("Not the expected type"),
                }
            }
        }
        _ => panic!("Not an array"),
    }
}

#[test]
fn variant_multi_dimensional_array() -> Result<(), crate::ArrayError> {
    for (length, dimensions, valid) in [
        (1, vec![1_u32], false),
        (2, vec![2], false),
        (2, vec![1, 2], true),
        (6, vec![1, 2, 3], true),
    ] {
        let result = Array::try_from((
            crate::array::values::Values::Int32(vec![10; length]),
            dimensions,
        ))
        .map(Variant::from);
        if valid {
            let value = result?;
            assert!(value.is_array());
            assert!(value.is_array_of_type(VariantScalarTypeId::Int32));
        } else {
            assert!(matches!(result, Err(crate::ArrayError::InvalidDimensions)));
        }
    }
    Ok(())
}

#[test]
fn index_of_array() {
    let range_context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let v = Variant::from(vec![1_i32, 2, 3]);
    assert!(v.is_array());

    let r = v
        .range_of(
            &NumericRange::default(),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap();
    assert_eq!(r.as_ref(), &v);

    let r = v
        .range_of(
            &NumericRange::from(1u32),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap();
    match r.as_ref() {
        Variant::Array(array) => {
            assert_eq!(array.len(), 1);
            assert_eq!(
                array
                    .values()
                    .get(0)
                    .map(Variant::from)
                    .expect("present array fixture value"),
                Variant::Int32(2)
            );
        }
        _ => panic!(),
    }

    let r = v
        .range_of(
            &NumericRange::try_from(1_u32..=2).expect("valid range fixture"),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap();
    match r.as_ref() {
        Variant::Array(array) => {
            assert_eq!(array.len(), 2);
            assert_eq!(
                array
                    .values()
                    .get(0)
                    .map(Variant::from)
                    .expect("present array fixture value"),
                Variant::Int32(2)
            );
            assert_eq!(
                array
                    .values()
                    .get(1)
                    .map(Variant::from)
                    .expect("present array fixture value"),
                Variant::Int32(3)
            );
        }
        _ => panic!(),
    }

    let r = v
        .range_of(
            &NumericRange::try_from(1_u32..=200).expect("valid range fixture"),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap();
    match r.as_ref() {
        Variant::Array(array) => {
            assert_eq!(array.len(), 2);
        }
        _ => panic!(),
    }

    let r = v
        .range_of(
            &NumericRange::try_from(3_u32..=200).expect("valid range fixture"),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap_err();
    assert_eq!(r, StatusCode::BadIndexRangeNoData);
}

#[test]
fn index_of_string() {
    let range_context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let v: Variant = "Hello World".into();

    let r = v
        .range_of(
            &NumericRange::default(),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap();
    assert_eq!(r.as_ref(), &v);

    // Letter W
    let r = v
        .range_of(
            &NumericRange::from(6u32),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap();
    assert_eq!(r.as_ref(), &Variant::from("W"));

    let r = v
        .range_of(
            &NumericRange::try_from(6_u32..=100).expect("valid range fixture"),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap();
    assert_eq!(r.as_ref(), &Variant::from("World"));

    let r = v
        .range_of(
            &NumericRange::try_from(11_u32..=200).expect("valid range fixture"),
            DecodeScope::new(range_context.allocation_budget()),
        )
        .unwrap_err();
    assert_eq!(r, StatusCode::BadIndexRangeNoData);
}

fn ensure_conversion_fails<'a>(v: &Variant, convert_to: Vec<impl Into<VariantTypeId<'a>>>) {
    convert_to.into_iter().for_each(|vt| {
        let t: VariantTypeId = vt.into();
        assert_eq!(v.convert(t), Variant::Empty);
    });
}

#[test]
fn variant_convert_bool() {
    let v: Variant = true.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(v.convert(VariantScalarTypeId::SByte), Variant::SByte(1));
    assert_eq!(v.convert(VariantScalarTypeId::Byte), Variant::Byte(1));
    assert_eq!(v.convert(VariantScalarTypeId::Double), Variant::Double(1.0));
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(1.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int16), Variant::Int16(1));
    assert_eq!(v.convert(VariantScalarTypeId::UInt16), Variant::UInt16(1));
    assert_eq!(v.convert(VariantScalarTypeId::Int32), Variant::Int32(1));
    assert_eq!(v.convert(VariantScalarTypeId::UInt32), Variant::UInt32(1));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(1));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(1));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::String,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_bool() {
    // String
    assert_eq!(
        Variant::from(false).cast(VariantScalarTypeId::String),
        Variant::from("false")
    );
    assert_eq!(
        Variant::from(true).cast(VariantScalarTypeId::String),
        Variant::from("true")
    );
}

#[test]
fn variant_convert_byte() {
    let v: Variant = 5u8.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(v.convert(VariantScalarTypeId::Double), Variant::Double(5.0));
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(5.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int16), Variant::Int16(5));
    assert_eq!(v.convert(VariantScalarTypeId::Int32), Variant::Int32(5));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(5));
    assert_eq!(v.convert(VariantScalarTypeId::SByte), Variant::SByte(5));
    assert_eq!(v.convert(VariantScalarTypeId::UInt16), Variant::UInt16(5));
    assert_eq!(v.convert(VariantScalarTypeId::UInt32), Variant::UInt32(5));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(5));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::String,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_byte() {
    let v: Variant = 5u8.into();
    // Boolean
    assert_eq!(
        Variant::from(11u8).cast(VariantScalarTypeId::Boolean),
        Variant::Empty
    );
    assert_eq!(
        Variant::from(1u8).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("5"));
}

#[test]
fn variant_convert_double() {
    let v: Variant = 12.5f64.into();
    assert_eq!(v.convert(v.type_id()), v);
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_double() {
    let v: Variant = 12.5f64.into();
    // Cast Boolean
    assert_eq!(
        Variant::from(11f64).cast(VariantScalarTypeId::Boolean),
        Variant::Empty
    );
    assert_eq!(
        Variant::from(1f64).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    //  Cast Byte, Float, Int16, Int32, Int64, SByte, UInt16, UInt32, UInt64
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(13u8));
    assert_eq!(v.cast(VariantScalarTypeId::Float), Variant::from(12.5f32));
    assert_eq!(v.cast(VariantScalarTypeId::Int16), Variant::from(13i16));
    assert_eq!(v.cast(VariantScalarTypeId::Int32), Variant::from(13i32));
    assert_eq!(v.cast(VariantScalarTypeId::Int64), Variant::from(13i64));
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(13i8));
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::from(13u16));
    assert_eq!(v.cast(VariantScalarTypeId::UInt32), Variant::from(13u32));
    assert_eq!(v.cast(VariantScalarTypeId::UInt64), Variant::from(13u64));
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("12.5"));
}

#[test]
fn variant_convert_float() {
    let v: Variant = 12.5f32.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(
        v.convert(VariantScalarTypeId::Double),
        Variant::Double(12.5)
    );
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_float() {
    let v: Variant = 12.5f32.into();
    // Boolean
    assert_eq!(
        Variant::from(11f32).cast(VariantScalarTypeId::Boolean),
        Variant::Empty
    );
    assert_eq!(
        Variant::from(1f32).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // Cast
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(13u8));
    assert_eq!(v.cast(VariantScalarTypeId::Int16), Variant::from(13i16));
    assert_eq!(v.cast(VariantScalarTypeId::Int32), Variant::from(13i32));
    assert_eq!(v.cast(VariantScalarTypeId::Int64), Variant::from(13i64));
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(13i8));
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::from(13u16));
    assert_eq!(v.cast(VariantScalarTypeId::UInt32), Variant::from(13u32));
    assert_eq!(v.cast(VariantScalarTypeId::UInt64), Variant::from(13u64));
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("12.5"));
}

#[test]
fn variant_convert_int16() {
    let v: Variant = 8i16.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(v.convert(VariantScalarTypeId::Double), Variant::Double(8.0));
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(8.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int32), Variant::Int32(8));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(8));
    assert_eq!(v.convert(VariantScalarTypeId::UInt32), Variant::UInt32(8));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(8));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_int16() {
    let v: Variant = 8i16.into();
    // Cast Boolean, Byte, SByte, String, UInt16
    assert_eq!(v.cast(VariantScalarTypeId::Boolean), Variant::Empty);
    assert_eq!(
        Variant::from(1i16).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(8u8));
    assert_eq!(
        Variant::from(-120i16).cast(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(8i8));
    assert_eq!(
        Variant::from(-137i16).cast(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("8"));
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::from(8u16));
}

#[test]
fn variant_convert_int32() {
    let v: Variant = 9i32.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(v.convert(VariantScalarTypeId::Double), Variant::Double(9.0));
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(9.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(9));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(9));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_int32() {
    let v: Variant = 9i32.into();
    // Boolean
    assert_eq!(v.cast(VariantScalarTypeId::Boolean), Variant::Empty);
    assert_eq!(
        Variant::from(1i32).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // Byte
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(9u8));
    assert_eq!(
        Variant::from(-120i32).cast(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    // Int16
    assert_eq!(v.cast(VariantScalarTypeId::Int16), Variant::from(9i16));
    // SByte
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(9i8));
    assert_eq!(
        Variant::from(-137i32).cast(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    // StatusCode
    let status_code = StatusCode::BadResourceUnavailable.set_semantics_changed(true);
    assert_eq!(
        Variant::from(status_code.bits() as i32).cast(VariantScalarTypeId::StatusCode),
        Variant::from(status_code)
    );
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("9"));
    // UInt16
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::from(9u16));
    assert_eq!(
        Variant::from(-120i32).cast(VariantScalarTypeId::UInt16),
        Variant::Empty
    );
    // UInt32
    assert_eq!(v.cast(VariantScalarTypeId::UInt32), Variant::from(9u32));
    assert_eq!(
        Variant::from(-120i32).cast(VariantScalarTypeId::UInt32),
        Variant::Empty
    );
}

#[test]
fn variant_convert_int64() {
    let v: Variant = 10i64.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(
        v.convert(VariantScalarTypeId::Double),
        Variant::Double(10.0)
    );
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(10.0));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_int64() {
    let v: Variant = 10i64.into();
    // Boolean
    assert_eq!(v.cast(VariantScalarTypeId::Boolean), Variant::Empty);
    assert_eq!(
        Variant::from(1i64).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // Byte
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(10u8));
    assert_eq!(
        Variant::from(-120i64).cast(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    // Int16
    assert_eq!(v.cast(VariantScalarTypeId::Int16), Variant::from(10i16));
    // SByte
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(10i8));
    assert_eq!(
        Variant::from(-137i64).cast(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    // StatusCode
    let status_code = StatusCode::BadResourceUnavailable.set_semantics_changed(true);
    assert_eq!(
        Variant::from(status_code.bits() as i64).cast(VariantScalarTypeId::StatusCode),
        Variant::from(status_code)
    );
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("10"));
    // UInt16
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::from(10u16));
    assert_eq!(
        Variant::from(-120i64).cast(VariantScalarTypeId::UInt16),
        Variant::Empty
    );
    // UInt32
    assert_eq!(v.cast(VariantScalarTypeId::UInt32), Variant::from(10u32));
    assert_eq!(
        Variant::from(-120i64).cast(VariantScalarTypeId::UInt32),
        Variant::Empty
    );
    // UInt64
    assert_eq!(v.cast(VariantScalarTypeId::UInt64), Variant::from(10u64));
    assert_eq!(
        Variant::from(-120i64).cast(VariantScalarTypeId::UInt32),
        Variant::Empty
    );
}

#[test]
fn variant_convert_sbyte() {
    let v: Variant = 12i8.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(
        v.convert(VariantScalarTypeId::Double),
        Variant::Double(12.0)
    );
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(12.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int16), Variant::Int16(12));
    assert_eq!(v.convert(VariantScalarTypeId::Int32), Variant::Int32(12));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(12));
    assert_eq!(v.convert(VariantScalarTypeId::UInt16), Variant::UInt16(12));
    assert_eq!(v.convert(VariantScalarTypeId::UInt32), Variant::UInt32(12));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(12));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_sbyte() {
    let v: Variant = 12i8.into();
    // Boolean
    assert_eq!(v.cast(VariantScalarTypeId::Boolean), Variant::Empty);
    assert_eq!(
        Variant::from(1i8).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // Byte
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(12u8));
    assert_eq!(
        Variant::from(-120i8).cast(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("12"));
}

#[test]
fn variant_convert_string() {
    let v = Variant::from("Reflexive Test");
    assert_eq!(v.convert(v.type_id()), v);
    // Boolean
    assert_eq!(
        Variant::from("1").convert(VariantScalarTypeId::Boolean),
        true.into()
    );
    assert_eq!(
        Variant::from("0").convert(VariantScalarTypeId::Boolean),
        false.into()
    );
    assert_eq!(
        Variant::from("true").convert(VariantScalarTypeId::Boolean),
        true.into()
    );
    assert_eq!(
        Variant::from("false").convert(VariantScalarTypeId::Boolean),
        false.into()
    );
    assert_eq!(
        Variant::from(" false").convert(VariantScalarTypeId::Boolean),
        Variant::Empty
    );
    // Byte
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::Byte),
        12u8.into()
    );
    assert_eq!(
        Variant::from("256").convert(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    // Double
    assert_eq!(
        Variant::from("12.5").convert(VariantScalarTypeId::Double),
        12.5f64.into()
    );
    // Float
    assert_eq!(
        Variant::from("12.5").convert(VariantScalarTypeId::Float),
        12.5f32.into()
    );
    // Guid
    assert_eq!(
        Variant::from("d47a32c9-5ee7-43c1-a733-0fe30bf26b50").convert(VariantScalarTypeId::Guid),
        Guid::from_str("d47a32c9-5ee7-43c1-a733-0fe30bf26b50")
            .unwrap()
            .into()
    );
    // Int16
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::Int16),
        12i16.into()
    );
    assert_eq!(
        Variant::from("65536").convert(VariantScalarTypeId::Int16),
        Variant::Empty
    );
    // Int32
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::Int32),
        12i32.into()
    );
    assert_eq!(
        Variant::from("2147483648").convert(VariantScalarTypeId::Int32),
        Variant::Empty
    );
    // Int64
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::Int64),
        12i64.into()
    );
    assert_eq!(
        Variant::from("9223372036854775808").convert(VariantScalarTypeId::Int64),
        Variant::Empty
    );
    // SByte
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::SByte),
        12i8.into()
    );
    assert_eq!(
        Variant::from("128").convert(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    assert_eq!(
        Variant::from("-129").convert(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    // UInt16
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::UInt16),
        12u16.into()
    );
    assert_eq!(
        Variant::from("65536").convert(VariantScalarTypeId::UInt16),
        Variant::Empty
    );
    // UInt32
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::UInt32),
        12u32.into()
    );
    assert_eq!(
        Variant::from("4294967296").convert(VariantScalarTypeId::UInt32),
        Variant::Empty
    );
    // UInt64
    assert_eq!(
        Variant::from("12").convert(VariantScalarTypeId::UInt64),
        12u64.into()
    );
    assert_eq!(
        Variant::from("18446744073709551615").convert(VariantScalarTypeId::UInt32),
        Variant::Empty
    );
    // Impermissible
    let v = Variant::from("xxx");
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_string() {
    // DateTime
    let now = DateTime::now();
    let now_s = format!("{now}");
    let now_v: Variant = now.into();
    assert_eq!(
        Variant::from(now_s).cast(VariantScalarTypeId::DateTime),
        now_v
    );
    // ExpandedNodeId
    assert_eq!(
        Variant::from("svr=5;ns=22;s=Hello World").cast(VariantScalarTypeId::ExpandedNodeId),
        ExpandedNodeId {
            node_id: NodeId::new(22, "Hello World"),
            namespace_uri: UAString::null(),
            server_index: 5,
        }
        .into()
    );
    // NodeId
    assert_eq!(
        Variant::from("ns=22;s=Hello World").cast(VariantScalarTypeId::NodeId),
        NodeId::new(22, "Hello World").into()
    );
    // LocalizedText
    assert_eq!(
        Variant::from("Localized Text").cast(VariantScalarTypeId::LocalizedText),
        LocalizedText::new("", "Localized Text").into()
    );
    // QualifiedName
    assert_eq!(
        Variant::from("Qualified Name").cast(VariantScalarTypeId::QualifiedName),
        QualifiedName::new(0, "Qualified Name").into()
    );
}

#[test]
fn variant_convert_uint16() {
    let v: Variant = 80u16.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(
        v.convert(VariantScalarTypeId::Double),
        Variant::Double(80.0)
    );
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(80.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int16), Variant::Int16(80));
    assert_eq!(v.convert(VariantScalarTypeId::Int32), Variant::Int32(80));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(80));
    assert_eq!(
        v.convert(VariantScalarTypeId::StatusCode),
        Variant::StatusCode(StatusCode::from(80 << 16))
    );
    assert_eq!(v.convert(VariantScalarTypeId::UInt32), Variant::UInt32(80));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(80));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::String,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_convert_array() {
    let v = crate::array::values::Values::try_from((
        VariantScalarTypeId::Int32,
        (vec![1, 2, 3, 4]).into_iter().map(Variant::from),
    ))
    .map(Array::from)
    .map(Variant::from)
    .expect("valid typed array fixture");
    assert_eq!(
        v.convert(VariantTypeId::Array(VariantScalarTypeId::Int64, None)),
        crate::array::values::Values::try_from((
            VariantScalarTypeId::Int64,
            (vec![1i64, 2i64, 3i64, 4i64])
                .into_iter()
                .map(Variant::from)
        ))
        .map(Array::from)
        .map(Variant::from)
        .expect("valid typed array fixture")
    );
    assert_eq!(
        v.convert(VariantTypeId::Array(VariantScalarTypeId::UInt64, None)),
        crate::array::values::Values::try_from((
            VariantScalarTypeId::UInt64,
            (vec![1u64, 2u64, 3u64, 4u64])
                .into_iter()
                .map(Variant::from)
        ))
        .map(Array::from)
        .map(Variant::from)
        .expect("valid typed array fixture")
    );

    ensure_conversion_fails(
        &v,
        vec![
            VariantTypeId::Scalar(VariantScalarTypeId::Int32),
            VariantTypeId::Array(VariantScalarTypeId::ByteString, None),
            VariantTypeId::Empty,
            VariantTypeId::Array(VariantScalarTypeId::Int32, Some(&[2, 2])),
            VariantTypeId::Array(VariantScalarTypeId::Int32, Some(&[3, 3])),
        ],
    );

    let v = crate::array::values::Values::try_from((
        VariantScalarTypeId::Int32,
        (vec![1, 2, 3, 4]).into_iter().map(Variant::from),
    ))
    .and_then(|values| Array::try_from((values, vec![2u32, 2u32])))
    .map(Variant::from)
    .expect("valid typed array fixture");
    assert_eq!(
        v.convert(VariantTypeId::Array(VariantScalarTypeId::Int64, None)),
        crate::array::values::Values::try_from((
            VariantScalarTypeId::Int64,
            (vec![1i64, 2i64, 3i64, 4i64])
                .into_iter()
                .map(Variant::from)
        ))
        .and_then(|values| Array::try_from((values, vec![2u32, 2u32])))
        .map(Variant::from)
        .expect("valid typed array fixture")
    );
    assert_eq!(
        v.convert(VariantTypeId::Array(
            VariantScalarTypeId::Int64,
            Some(&[2, 2])
        )),
        crate::array::values::Values::try_from((
            VariantScalarTypeId::Int64,
            (vec![1i64, 2i64, 3i64, 4i64])
                .into_iter()
                .map(Variant::from)
        ))
        .and_then(|values| Array::try_from((values, vec![2u32, 2u32])))
        .map(Variant::from)
        .expect("valid typed array fixture")
    );

    ensure_conversion_fails(
        &v,
        vec![
            VariantTypeId::Scalar(VariantScalarTypeId::Int32),
            VariantTypeId::Array(VariantScalarTypeId::ByteString, None),
            VariantTypeId::Array(VariantScalarTypeId::Int64, Some(&[4])),
        ],
    )
}

#[test]
fn variant_cast_array() {
    let v = crate::array::values::Values::try_from((
        VariantScalarTypeId::Int32,
        (vec![1, 2, 3, 4]).into_iter().map(Variant::from),
    ))
    .map(Array::from)
    .map(Variant::from)
    .expect("valid typed array fixture");
    assert_eq!(
        v.cast(VariantTypeId::Array(VariantScalarTypeId::Int16, None)),
        crate::array::values::Values::try_from((
            VariantScalarTypeId::Int16,
            (vec![1i16, 2i16, 3i16, 4i16])
                .into_iter()
                .map(Variant::from)
        ))
        .map(Array::from)
        .map(Variant::from)
        .expect("valid typed array fixture")
    );
    assert_eq!(
        v.cast(VariantTypeId::Array(
            VariantScalarTypeId::Int16,
            Some(&[2, 2])
        )),
        crate::array::values::Values::try_from((
            VariantScalarTypeId::Int16,
            (vec![1i16, 2i16, 3i16, 4i16])
                .into_iter()
                .map(Variant::from)
        ))
        .and_then(|values| Array::try_from((values, vec![2u32, 2u32])))
        .map(Variant::from)
        .expect("valid typed array fixture")
    );
    assert_eq!(
        v.cast(VariantTypeId::Array(
            VariantScalarTypeId::Int16,
            Some(&[1, 1, 1, 4])
        )),
        crate::array::values::Values::try_from((
            VariantScalarTypeId::Int16,
            (vec![1i16, 2i16, 3i16, 4i16])
                .into_iter()
                .map(Variant::from)
        ))
        .and_then(|values| Array::try_from((values, vec![1u32, 1u32, 1u32, 4u32])))
        .map(Variant::from)
        .expect("valid typed array fixture")
    );
    assert_eq!(
        v.cast(VariantTypeId::Array(
            VariantScalarTypeId::Int16,
            Some(&[3, 3])
        )),
        Variant::Empty
    );
}

#[test]
fn variant_cast_uint16() {
    let v: Variant = 80u16.into();
    // Boolean
    assert_eq!(v.cast(VariantScalarTypeId::Boolean), Variant::Empty);
    assert_eq!(
        Variant::from(1u16).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // Byte
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(80u8));
    assert_eq!(
        Variant::from(256u16).cast(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    // SByte
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(80i8));
    assert_eq!(
        Variant::from(128u16).cast(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("80"));
}

#[test]
fn variant_convert_uint32() {
    let v: Variant = 23u32.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(
        v.convert(VariantScalarTypeId::Double),
        Variant::Double(23.0)
    );
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(23.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int32), Variant::Int32(23));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(23));
    assert_eq!(v.convert(VariantScalarTypeId::UInt32), Variant::UInt32(23));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(23));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_uint32() {
    let v: Variant = 23u32.into();
    // Boolean
    assert_eq!(v.cast(VariantScalarTypeId::Boolean), Variant::Empty);
    assert_eq!(
        Variant::from(1u32).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // Byte
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(23u8));
    assert_eq!(
        Variant::from(256u32).cast(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    // Int16
    assert_eq!(v.cast(VariantScalarTypeId::Int16), Variant::from(23i16));
    assert_eq!(
        Variant::from(102256u32).cast(VariantScalarTypeId::Int16),
        Variant::Empty
    );
    // SByte
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(23i8));
    assert_eq!(
        Variant::from(128u32).cast(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    // StatusCode
    let status_code = StatusCode::BadResourceUnavailable.set_semantics_changed(true);
    assert_eq!(
        Variant::from(status_code.bits()).cast(VariantScalarTypeId::StatusCode),
        Variant::from(status_code)
    );
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("23"));
    // UInt16
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::from(23u16));
    assert_eq!(
        Variant::from(102256u32).cast(VariantScalarTypeId::UInt16),
        Variant::Empty
    );
}

#[test]
fn variant_convert_uint64() {
    let v: Variant = 43u64.into();
    assert_eq!(v.convert(v.type_id()), v);
    // All these are implicit conversions expected to succeed
    assert_eq!(
        v.convert(VariantScalarTypeId::Double),
        Variant::Double(43.0)
    );
    assert_eq!(v.convert(VariantScalarTypeId::Float), Variant::Float(43.0));
    assert_eq!(v.convert(VariantScalarTypeId::Int64), Variant::Int64(43));
    assert_eq!(v.convert(VariantScalarTypeId::UInt64), Variant::UInt64(43));
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_uint64() {
    let v: Variant = 43u64.into();
    // Boolean
    assert_eq!(v.cast(VariantScalarTypeId::Boolean), Variant::Empty);
    assert_eq!(
        Variant::from(1u64).cast(VariantScalarTypeId::Boolean),
        Variant::from(true)
    );
    // Byte
    assert_eq!(v.cast(VariantScalarTypeId::Byte), Variant::from(43u8));
    assert_eq!(
        Variant::from(256u64).cast(VariantScalarTypeId::Byte),
        Variant::Empty
    );
    // Int16
    assert_eq!(v.cast(VariantScalarTypeId::Int16), Variant::from(43i16));
    assert_eq!(
        Variant::from(102256u64).cast(VariantScalarTypeId::Int16),
        Variant::Empty
    );
    // SByte
    assert_eq!(v.cast(VariantScalarTypeId::SByte), Variant::from(43i8));
    assert_eq!(
        Variant::from(128u64).cast(VariantScalarTypeId::SByte),
        Variant::Empty
    );
    // StatusCode
    let status_code = StatusCode::BadResourceUnavailable.set_semantics_changed(true);
    assert_eq!(
        Variant::from(status_code.bits() as u64).cast(VariantScalarTypeId::StatusCode),
        Variant::from(status_code)
    );
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), Variant::from("43"));
    // UInt16
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::from(43u16));
    assert_eq!(
        Variant::from(102256u64).cast(VariantScalarTypeId::UInt16),
        Variant::Empty
    );
    // UInt32
    assert_eq!(v.cast(VariantScalarTypeId::UInt32), Variant::from(43u32));
    assert_eq!(
        Variant::from(4294967298u64).cast(VariantScalarTypeId::UInt32),
        Variant::Empty
    );
}

#[test]
fn variant_cast_date_time() {
    let now = DateTime::now();
    let now_s = format!("{now}");
    assert_eq!(
        Variant::from(now).cast(VariantScalarTypeId::String),
        now_s.into()
    );
}

#[test]
fn variant_convert_guid() {
    let v = Variant::from(Guid::new());
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::Double,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_guid() {
    let g = Guid::new();
    let v = Variant::from(g);
    // ByteString
    let b = ByteString::from(g);
    assert_eq!(v.cast(VariantScalarTypeId::ByteString), b.into());
    // String
    assert_eq!(v.cast(VariantScalarTypeId::String), format!("{g}").into());
}

#[test]
fn variant_convert_status_code() {
    let v = Variant::from(StatusCode::BadInvalidArgument);
    assert_eq!(v.convert(v.type_id()), v);
    // Implicit Int32, Int64, UInt32, UInt64
    assert_eq!(
        v.convert(VariantScalarTypeId::Int32),
        Variant::Int32(-2136276992i32)
    ); // 0x80AB_0000 overflows to negative
    assert_eq!(
        v.convert(VariantScalarTypeId::Int64),
        Variant::Int64(0x80AB_0000)
    );
    assert_eq!(
        v.convert(VariantScalarTypeId::UInt32),
        Variant::UInt32(0x80AB_0000)
    );
    assert_eq!(
        v.convert(VariantScalarTypeId::UInt64),
        Variant::UInt64(0x80AB_0000)
    );
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::Double,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_status_code() {
    let status_code = StatusCode::BadResourceUnavailable.set_semantics_changed(true);
    let v = Variant::from(status_code);
    // Cast UInt16 (BadResourceUnavailable == 0x8004_0000)
    assert_eq!(v.cast(VariantScalarTypeId::UInt16), Variant::UInt16(0x8004));
}

#[test]
fn variant_convert_byte_string() {
    let v = Variant::from(ByteString::from(b"test"));
    assert_eq!(v.convert(v.type_id()), v);
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::Double,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::String,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_byte_string() {
    let g = Guid::new();
    let v = Variant::from(ByteString::from(g));
    // Guid
    assert_eq!(v.cast(VariantScalarTypeId::Guid), g.into());
}

#[test]
fn variant_convert_qualified_name() {
    let v = Variant::from(QualifiedName::new(123, "hello"));
    assert_eq!(v.convert(v.type_id()), v);
    // LocalizedText
    assert_eq!(
        v.convert(VariantScalarTypeId::LocalizedText),
        Variant::from(LocalizedText::new("", "hello"))
    );
    // String
    assert_eq!(
        v.convert(VariantScalarTypeId::String),
        Variant::from("hello")
    );
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::Double,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_convert_localized_text() {
    let v = Variant::from(LocalizedText::new("fr-FR", "bonjour"));
    assert_eq!(v.convert(v.type_id()), v);
    // String
    assert_eq!(
        v.convert(VariantScalarTypeId::String),
        Variant::from("bonjour")
    );
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::Double,
            VariantScalarTypeId::ExpandedNodeId,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::StatusCode,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_convert_node_id() {
    let v = Variant::from(NodeId::new(99, "my node"));
    assert_eq!(v.convert(v.type_id()), v);
    // ExpandedNodeId
    assert_eq!(
        v.convert(VariantScalarTypeId::ExpandedNodeId),
        Variant::from(ExpandedNodeId {
            node_id: NodeId::new(99, "my node"),
            namespace_uri: UAString::null(),
            server_index: 0,
        })
    );
    // String
    assert_eq!(
        v.convert(VariantScalarTypeId::String),
        Variant::from("ns=99;s=my node")
    );
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::Double,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_convert_expanded_node_id() {
    let v = Variant::from(ExpandedNodeId {
        node_id: NodeId::new(22, "Hello World"),
        namespace_uri: UAString::null(),
        server_index: 5,
    });
    assert_eq!(v.convert(v.type_id()), v);
    // String
    assert_eq!(
        v.convert(VariantScalarTypeId::String),
        Variant::from("svr=5;ns=22;s=Hello World")
    );
    // Impermissible
    ensure_conversion_fails(
        &v,
        vec![
            VariantScalarTypeId::Boolean,
            VariantScalarTypeId::Byte,
            VariantScalarTypeId::ByteString,
            VariantScalarTypeId::DateTime,
            VariantScalarTypeId::Double,
            VariantScalarTypeId::Float,
            VariantScalarTypeId::Guid,
            VariantScalarTypeId::Int16,
            VariantScalarTypeId::Int32,
            VariantScalarTypeId::Int64,
            VariantScalarTypeId::NodeId,
            VariantScalarTypeId::SByte,
            VariantScalarTypeId::LocalizedText,
            VariantScalarTypeId::QualifiedName,
            VariantScalarTypeId::UInt16,
            VariantScalarTypeId::UInt32,
            VariantScalarTypeId::UInt64,
            VariantScalarTypeId::XmlElement,
        ],
    );
}

#[test]
fn variant_cast_expanded_node_id() {
    let v = Variant::from(ExpandedNodeId {
        node_id: NodeId::new(22, "Hello World"),
        namespace_uri: UAString::null(),
        server_index: 5,
    });
    // NodeId
    assert_eq!(
        v.cast(VariantScalarTypeId::NodeId),
        Variant::from(NodeId::new(22, "Hello World"))
    );
}

#[test]
fn variant_bytestring_to_bytearray() {
    let bytes = ByteString::from(&[1, 2, 3, 4]);
    let array = Array::from(bytes);
    let crate::array::values::Values::Byte(values) = array.into_values() else {
        panic!("ByteString conversion changed its wire type");
    };
    assert_eq!(values, [1, 2, 3, 4]);
}

// TODO arrays

#[test]
fn text_ranges_preserve_unicode_and_reject_failures_before_mutation() -> Result<(), StatusCode> {
    let range_context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let text_scope = DecodeScope::new(range_context.allocation_budget());
    let original = Variant::from("水位😀abc");
    assert_eq!(
        original
            .range_of(
                &NumericRange::from(0_u32),
                DecodeScope::new(range_context.allocation_budget())
            )?
            .as_ref(),
        &Variant::from("水")
    );
    let selected: NumericRange = "1:2".parse().expect("valid Unicode range");
    assert_eq!(
        original
            .range_of(
                &selected,
                DecodeScope::new(range_context.allocation_budget())
            )?
            .as_ref(),
        &Variant::from("位😀")
    );
    assert_eq!(
        original
            .with_range(
                &selected,
                &Variant::from("xyz"),
                DecodeScope::new(range_context.allocation_budget())
            )
            .map(|_| ()),
        Err(StatusCode::BadIndexRangeDataMismatch)
    );
    assert_eq!(original, Variant::from("水位😀abc"));
    let target = original.with_range(
        &selected,
        &Variant::from("AB"),
        DecodeScope::new(range_context.allocation_budget()),
    )?;
    assert_eq!(target.as_ref(), &Variant::from("水ABabc"));
    assert!(UAString::from("水位").substring(1, 0, &text_scope).is_err());
    assert!(ByteString::from(vec![0_u8, 1, 2, 3])
        .substring(3, 1, &text_scope)
        .is_err());
    let range: NumericRange = "0:1,1:2".parse().expect("valid suffix replacement");
    let original = Variant::from(vec!["A水B", "短"]);
    assert_eq!(
        original
            .with_range(
                &range,
                &Variant::from(vec!["🙂Z", "XY"]),
                DecodeScope::new(range_context.allocation_budget())
            )
            .map(|_| ()),
        Err(StatusCode::BadIndexRangeNoData)
    );
    assert_eq!(original, Variant::from(vec!["A水B", "短"]));
    let input = Variant::from(vec!["A水B", "C字D"]);
    let target = input.with_range(
        &range,
        &Variant::from(vec!["🙂Z", "XY"]),
        DecodeScope::new(range_context.allocation_budget()),
    )?;
    assert_eq!(target.as_ref(), &Variant::from(vec!["A🙂Z", "CXY"]));
    let original = Variant::from(vec![ByteString::from(b"abcd"), ByteString::from(b"xy")]);
    let replacement = Variant::from(vec![ByteString::from(b"12"), ByteString::from(b"34")]);
    assert_eq!(
        original
            .with_range(
                &range,
                &replacement,
                DecodeScope::new(range_context.allocation_budget())
            )
            .map(|_| ()),
        Err(StatusCode::BadIndexRangeNoData)
    );
    assert_eq!(
        original,
        Variant::from(vec![ByteString::from(b"abcd"), ByteString::from(b"xy")])
    );
    let input = Variant::from(vec![ByteString::from(b"abcd"), ByteString::from(b"wxyz")]);
    let target = input.with_range(
        &range,
        &replacement,
        DecodeScope::new(range_context.allocation_budget()),
    )?;
    assert_eq!(
        target.as_ref(),
        &Variant::from(vec![ByteString::from(b"a12d"), ByteString::from(b"w34z")])
    );
    Ok(())
}

#[test]
fn every_small_three_dimensional_selection_matches_cartesian_coordinates() -> Result<(), StatusCode>
{
    let range_context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let source = Variant::try_from(((0_i32..24).collect::<Vec<_>>(), vec![2, 3, 4]))
        .expect("valid three-dimensional fixture");
    for x0 in 0..2_u32 {
        for x1 in x0..2 {
            for y0 in 0..3_u32 {
                for y1 in y0..3 {
                    for z0 in 0..4_u32 {
                        for z1 in z0..4 {
                            let axes = [(x0, x1), (y0, y1), (z0, z1)].map(|(first, last)| {
                                crate::numeric_range::Axis::try_from(first..=last)
                                    .expect("ordered Cartesian test interval")
                            });
                            let range = NumericRange::from(axes.as_slice());
                            let mut expected = Vec::new();
                            for x in x0..=x1 {
                                for y in y0..=y1 {
                                    for z in z0..=z1 {
                                        expected.push((x * 12 + y * 4 + z) as i32);
                                    }
                                }
                            }
                            let dimensions = vec![x1 - x0 + 1, y1 - y0 + 1, z1 - z0 + 1];
                            let expected = Variant::try_from((expected, dimensions.clone()))
                                .expect("valid Cartesian selected shape");
                            assert_eq!(
                                source
                                    .range_of(
                                        &range,
                                        DecodeScope::new(range_context.allocation_budget())
                                    )?
                                    .as_ref(),
                                &expected,
                                "{range}"
                            );
                            let selected_count =
                                dimensions.iter().map(|n| *n as usize).product::<usize>();
                            let replacement =
                                Variant::try_from((vec![-1_i32; selected_count], dimensions))
                                    .expect("valid Cartesian replacement");
                            let updated = source.with_range(
                                &range,
                                &replacement,
                                DecodeScope::new(range_context.allocation_budget()),
                            )?;
                            let mut whole = (0_i32..24).collect::<Vec<_>>();
                            for x in x0..=x1 {
                                for y in y0..=y1 {
                                    for z in z0..=z1 {
                                        whole[(x * 12 + y * 4 + z) as usize] = -1;
                                    }
                                }
                            }
                            assert_eq!(
                                updated.as_ref(),
                                &Variant::try_from((whole, vec![2, 3, 4]))
                                    .expect("valid updated shape")
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn scoped_range_refusal_keeps_original_owner_and_recovers_same_domain(
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let budget = context.allocation_budget().clone();
    let namespace_bytes = budget.used_bytes();
    let prototype = Variant::try_from(((0_i32..16).collect::<Vec<_>>(), vec![4, 4]))?;
    let scope = DecodeScope::new(&budget);
    let source = crate::admission::cloning::AdmittedClone::try_clone(&prototype, &scope)?;
    let source = scope.finish(source);
    let baseline = budget.used_bytes();
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(pressure.grow(budget.limit() - baseline));
    let range: NumericRange = "1:2,0:1".parse()?;
    let patch = Variant::try_from((vec![90_i32, 91, 92, 93], vec![2, 2]))?;
    let denied = source
        .as_ref()
        .with_range(&range, &patch, DecodeScope::new(&budget));
    assert!(matches!(denied, Err(StatusCode::BadEncodingLimitsExceeded)));
    assert_eq!(source.as_ref(), &prototype);
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(pressure);
    assert_eq!(budget.used_bytes(), baseline);
    let replaced = source
        .as_ref()
        .with_range(&range, &patch, DecodeScope::new(&budget))?;
    assert_eq!(source.as_ref(), &prototype);
    drop(replaced);
    assert_eq!(budget.used_bytes(), baseline);
    drop(source);
    assert_eq!(budget.used_bytes(), namespace_bytes);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_event_array_metadata_refusal_precedes_element_factory_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let budget = context.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(pressure.grow(budget.limit() - baseline));
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let result = crate::event_field::select_native_array::<u32>(
        context.namespaces(),
        &NumericRange::default(),
        3,
        |index, _, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(index as u32)
        },
    );
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    drop(pressure);
    let result = crate::event_field::select_native_array::<u32>(
        context.namespaces(),
        &NumericRange::default(),
        3,
        |index, _, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(index as u32)
        },
    )?;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(result.as_ref(), &Variant::from(vec![0u32, 1, 2]));
    drop(result);
    assert_eq!(budget.used_bytes(), baseline);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn event_field_quota_is_not_disguised_as_missing_data() -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let budget = context.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(pressure.grow(budget.limit() - baseline));
    let prototype = UAString::from("original field");
    let result = crate::event_field::EventField::select_value(
        &prototype,
        context.namespaces(),
        crate::AttributeId::Value,
        &NumericRange::default(),
        &[],
    );
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    drop(pressure);
    let field = crate::event_field::EventField::select_value(
        &prototype,
        context.namespaces(),
        crate::AttributeId::Value,
        &NumericRange::default(),
        &[],
    )?;
    assert_eq!(field.as_ref(), &Variant::String(prototype));
    drop(field);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn numeric_range_lexical_scratch_retires_while_actual_axes_remain_owned(
) -> Result<(), Box<dyn std::error::Error>> {
    let axes_bytes = 3 * std::mem::size_of::<crate::numeric_range::Axis>();
    let root226 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root226
            .checked_add(axes_bytes + 5)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let scope = DecodeScope::new(&budget);
    let options = crate::DecodingOptions::default();
    let options = options.with_scope(&scope);
    let wire = [5u8, 0, 0, 0, b'0', b',', b'1', b',', b'2'];
    let range = <NumericRange as crate::SimpleBinaryDecodable>::decode(
        &mut std::io::Cursor::new(wire),
        &options,
    )?;
    assert_eq!(range.axes().len(), 3);
    assert_eq!(
        budget.used_bytes(),
        axes_bytes + root226,
        "retired lexical input still occupies range credit"
    );
    let owned = scope.finish(range);
    assert_eq!(budget.used_bytes(), axes_bytes + root226);
    drop(owned);
    assert_eq!(budget.used_bytes(), root226);
    Ok(())
}

#[test]
fn data_value_selection_preserves_empty_status_and_actual_timestamp_provenance(
) -> Result<(), StatusCode> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let budget = context.allocation_budget();
    let baseline = budget.used_bytes();
    let source_time =
        DateTime::from_str("2026-10-18T01:02:03.1234567Z").expect("valid source timestamp fixture");
    let server_time =
        DateTime::from_str("2026-10-18T01:02:04.7654321Z").expect("valid server timestamp fixture");
    for value in [None, Some(Variant::UInt32(42))] {
        let original = DataValue {
            value,
            status: Some(StatusCode::BadNoCommunication),
            source_timestamp: Some(source_time),
            source_picoseconds: Some(17),
            server_timestamp: Some(server_time),
            server_picoseconds: Some(29),
        };
        for (timestamps, source, server) in [
            (crate::TimestampsToReturn::Both, true, true),
            (crate::TimestampsToReturn::Source, true, false),
            (crate::TimestampsToReturn::Server, false, true),
            (crate::TimestampsToReturn::Neither, false, false),
        ] {
            let selected = original.select(&NumericRange::default(), timestamps, budget)?;
            assert_eq!(selected.value, original.value);
            assert_eq!(selected.status, original.status);
            assert_eq!(selected.source_timestamp, source.then_some(source_time));
            assert_eq!(selected.source_picoseconds, source.then_some(17));
            assert_eq!(selected.server_timestamp, server.then_some(server_time));
            assert_eq!(selected.server_picoseconds, server.then_some(29));
        }
        assert!(matches!(
            original.select(
                &NumericRange::default(),
                crate::TimestampsToReturn::Invalid,
                budget
            ),
            Err(StatusCode::BadTimestampsToReturnInvalid)
        ));
    }
    let absent = DataValue {
        server_timestamp: Some(server_time),
        ..DataValue::null()
    };
    let selected = absent.select(
        &NumericRange::default(),
        crate::TimestampsToReturn::Both,
        budget,
    )?;
    assert_eq!(selected.source_timestamp, None);
    assert_eq!(selected.server_timestamp, Some(server_time));
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn data_value_selection_distinguishes_missing_range_from_admission_failure(
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let budget = context.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let prototype = DataValue::value_only(vec![11_i32, 22, 33]);
    let scope = DecodeScope::new(&budget);
    let original = crate::admission::Decoded::cloned(&prototype, scope)?;
    let held = budget.used_bytes();
    let range = NumericRange::from(1u32);
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(pressure.grow(budget.limit() - held));
    assert!(matches!(
        original.select(&range, crate::TimestampsToReturn::Both, &budget),
        Err(StatusCode::BadEncodingLimitsExceeded)
    ));
    assert_eq!(original.as_ref(), &prototype);
    drop(pressure);
    let selected = original.select(&range, crate::TimestampsToReturn::Both, &budget)?;
    assert_eq!(selected.value, Some(Variant::from(vec![22_i32])));
    assert_eq!(selected.source_timestamp, None);
    drop(selected);
    assert_eq!(budget.used_bytes(), held);
    let missing = original.select(
        &NumericRange::from(9u32),
        crate::TimestampsToReturn::Both,
        &budget,
    )?;
    assert_eq!(missing.value, None);
    assert_eq!(missing.status, Some(StatusCode::BadIndexRangeNoData));
    drop(missing);
    drop(original);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}
