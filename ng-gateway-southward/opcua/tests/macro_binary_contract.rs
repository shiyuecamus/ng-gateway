//! Current native generator contracts exercised through the actual OPC UA driver dependencies.

use opcua_types::{BinaryDecodable, BinaryEncodable, ContextOwned, StatusCode};
use std::{error::Error, io::Cursor};

#[derive(Debug, opcua_macros::BinaryEncodable, opcua_macros::BinaryDecodable)]
struct IgnoredOptional {
    #[opcua(ignore, optional)]
    retained: Option<u32>,
    #[opcua(optional)]
    wire: Option<u32>,
}

#[derive(Debug, opcua_macros::BinaryDecodable)]
struct OneOptional {
    #[opcua(optional)]
    wire: Option<u32>,
}

#[test]
fn ignored_optional_fields_do_not_consume_wire_mask_positions() -> Result<(), Box<dyn Error>> {
    let owner = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let context = owner.context();
    for retained in [None, Some(99)] {
        let value = IgnoredOptional {
            retained,
            wire: Some(37),
        };
        let mut bytes = Vec::new();
        value.encode(&mut bytes, &context)?;
        assert_eq!(value.retained, retained);
        assert_eq!(bytes, [1, 0, 0, 0, 37, 0, 0, 0]);
        assert_eq!(value.byte_len(&context), bytes.len());
        let mut input = Cursor::new(bytes.as_slice());
        let decoded = IgnoredOptional::decode(&mut input, &context)?;
        assert_eq!(decoded.retained, None);
        assert_eq!(decoded.wire, Some(37));
        assert_eq!(input.position(), bytes.len() as u64);
    }
    Ok(())
}

#[test]
fn unassigned_binary_optional_bits_are_rejected_before_a_value_is_published() {
    let owner = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let context = owner.context();
    for mask in [2u32, 0x80000000, 0xffffffff] {
        let bytes = mask.to_le_bytes();
        let mut input = Cursor::new(bytes);
        let result = OneOptional::decode(&mut input, &context);
        assert!(matches!(result, Err(ref error) if error.status() == StatusCode::BadDecodingError));
    }
}

#[test]
fn fixed_optional_vectors_preserve_presence_value_and_exact_consumption(
) -> Result<(), Box<dyn Error>> {
    let owner = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let context = owner.context();
    for (bytes, expected) in [
        (vec![0, 0, 0, 0], None),
        (vec![1, 0, 0, 0, 37, 0, 0, 0], Some(37)),
    ] {
        let mut input = Cursor::new(bytes.as_slice());
        let decoded = OneOptional::decode(&mut input, &context)?;
        assert_eq!(decoded.wire, expected);
        assert_eq!(input.position(), bytes.len() as u64);
    }
    Ok(())
}

#[derive(Default, Debug, opcua_macros::BinaryEncodable, opcua_macros::BinaryDecodable)]
struct ThirtyTwoOptional {
    #[opcua(optional)]
    field_0: Option<u32>,
    #[opcua(optional)]
    field_1: Option<u32>,
    #[opcua(optional)]
    field_2: Option<u32>,
    #[opcua(optional)]
    field_3: Option<u32>,
    #[opcua(optional)]
    field_4: Option<u32>,
    #[opcua(optional)]
    field_5: Option<u32>,
    #[opcua(optional)]
    field_6: Option<u32>,
    #[opcua(optional)]
    field_7: Option<u32>,
    #[opcua(optional)]
    field_8: Option<u32>,
    #[opcua(optional)]
    field_9: Option<u32>,
    #[opcua(optional)]
    field_10: Option<u32>,
    #[opcua(optional)]
    field_11: Option<u32>,
    #[opcua(optional)]
    field_12: Option<u32>,
    #[opcua(optional)]
    field_13: Option<u32>,
    #[opcua(optional)]
    field_14: Option<u32>,
    #[opcua(optional)]
    field_15: Option<u32>,
    #[opcua(optional)]
    field_16: Option<u32>,
    #[opcua(optional)]
    field_17: Option<u32>,
    #[opcua(optional)]
    field_18: Option<u32>,
    #[opcua(optional)]
    field_19: Option<u32>,
    #[opcua(optional)]
    field_20: Option<u32>,
    #[opcua(optional)]
    field_21: Option<u32>,
    #[opcua(optional)]
    field_22: Option<u32>,
    #[opcua(optional)]
    field_23: Option<u32>,
    #[opcua(optional)]
    field_24: Option<u32>,
    #[opcua(optional)]
    field_25: Option<u32>,
    #[opcua(optional)]
    field_26: Option<u32>,
    #[opcua(optional)]
    field_27: Option<u32>,
    #[opcua(optional)]
    field_28: Option<u32>,
    #[opcua(optional)]
    field_29: Option<u32>,
    #[opcua(optional)]
    field_30: Option<u32>,
    #[opcua(optional)]
    field_31: Option<u32>,
}

#[test]
fn all_thirty_two_assigned_bits_are_valid_without_shift_overflow() -> Result<(), Box<dyn Error>> {
    let owner = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let context = owner.context();
    let value = ThirtyTwoOptional {
        field_31: Some(42),
        ..Default::default()
    };
    let mut bytes = Vec::new();
    value.encode(&mut bytes, &context)?;
    assert_eq!(bytes, [0, 0, 0, 128, 42, 0, 0, 0]);
    assert_eq!(value.byte_len(&context), bytes.len());
    let mut input = Cursor::new(bytes.as_slice());
    let decoded = ThirtyTwoOptional::decode(&mut input, &context)?;
    assert_eq!(decoded.field_31, Some(42));
    assert!(decoded.field_0.is_none());
    assert_eq!(input.position(), bytes.len() as u64);
    Ok(())
}

#[derive(Debug, opcua_macros::BinaryEncodable, opcua_macros::BinaryDecodable)]
struct Empty {}

#[derive(Debug, opcua_macros::BinaryEncodable, opcua_macros::BinaryDecodable)]
struct OnlyIgnoredOptional {
    #[opcua(ignore, optional)]
    retained: Option<u32>,
}

#[test]
fn truly_empty_and_all_ignored_shapes_have_no_wire_mask_or_payload() -> Result<(), Box<dyn Error>> {
    let owner = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let context = owner.context();
    let empty = Empty {};
    let ignored = OnlyIgnoredOptional { retained: Some(99) };
    let mut bytes = Vec::new();
    empty.encode(&mut bytes, &context)?;
    ignored.encode(&mut bytes, &context)?;
    assert!(bytes.is_empty());
    assert_eq!(empty.byte_len(&context), 0);
    assert_eq!(ignored.byte_len(&context), 0);
    assert_eq!(ignored.retained, Some(99));
    let mut input = Cursor::new(bytes.as_slice());
    let _empty = Empty::decode(&mut input, &context)?;
    let decoded = OnlyIgnoredOptional::decode(&mut input, &context)?;
    assert_eq!(decoded.retained, None);
    assert_eq!(input.position(), 0);
    Ok(())
}

#[derive(Debug, PartialEq, opcua_macros::BinaryEncodable, opcua_macros::BinaryDecodable)]
enum OneUnion {
    Null,
    Value(u32),
}

#[test]
fn union_generation_preserves_discriminant_length_and_invalid_rejection(
) -> Result<(), Box<dyn Error>> {
    let owner = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let context = owner.context();
    for (value, expected) in [
        (OneUnion::Null, vec![0, 0, 0, 0]),
        (OneUnion::Value(42), vec![1, 0, 0, 0, 42, 0, 0, 0]),
    ] {
        let mut bytes = Vec::new();
        value.encode(&mut bytes, &context)?;
        assert_eq!(bytes, expected);
        assert_eq!(value.byte_len(&context), bytes.len());
        let mut input = Cursor::new(bytes.as_slice());
        assert_eq!(OneUnion::decode(&mut input, &context)?, value);
        assert_eq!(input.position(), bytes.len() as u64);
    }
    let result = OneUnion::decode(&mut Cursor::new([2, 0, 0, 0]), &context);
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
    Ok(())
}

#[repr(i32)]
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    opcua_macros::BinaryEncodable,
    opcua_macros::BinaryDecodable,
    opcua_macros::UaEnum,
)]
enum FixedWidthEnum {
    Value = 7,
}

#[test]
fn ua_enum_uses_int32_wire_and_variant_and_rejects_unknown_values() -> Result<(), Box<dyn Error>> {
    let owner = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let context = owner.context();
    let value = FixedWidthEnum::Value;
    let mut bytes = Vec::new();
    value.encode(&mut bytes, &context)?;
    assert_eq!(bytes, [7, 0, 0, 0]);
    assert_eq!(value.byte_len(&context), 4);
    assert_eq!(
        opcua_types::IntoVariant::into_variant(value),
        opcua_types::Variant::from(7i32)
    );
    assert_eq!(
        FixedWidthEnum::decode(&mut Cursor::new(bytes), &context)?,
        value
    );
    let result = FixedWidthEnum::decode(&mut Cursor::new([8, 0, 0, 0]), &context);
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
    Ok(())
}
