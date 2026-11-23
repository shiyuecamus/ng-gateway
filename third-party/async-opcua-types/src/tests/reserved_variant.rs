//! Independent binary reserved-type vectors and original-domain owner/encoding contracts.

use crate::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    array::values::Values,
    namespaces::NamespaceMap,
    variant::reserved::{ReservedTypeId, ReservedValue},
    BinaryDecodable, BinaryEncodable, ContextOwned, DataValue, DecodingOptions, EncodingResult,
    StatusCode, Variant, VariantScalarTypeId, VariantTypeId,
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{error::Error, io::Cursor};

/// One bounded original domain supplies all nested values and their actual native consumers.
fn context() -> Result<ContextOwned, Box<dyn Error>> {
    Ok(ContextOwned::new_default(
        NamespaceMap::new(ByteBudget::try_new(64 * 1024)?),
        DecodingOptions {
            max_array_length: 4,
            max_byte_string_length: 32,
            ..DecodingOptions::default()
        },
    ))
}

/// Keep successful native data attached to its caller's original scope.
fn decode(wire: &[u8], context: &ContextOwned) -> EncodingResult<Decoded<Variant>> {
    let scope = DecodeScope::new(context.allocation_budget());
    let mut stream = Cursor::new(wire);
    let value = Variant::decode(&mut stream, &context.context().with_decode_scope(&scope))?;
    assert_eq!(stream.position(), wire.len() as u64);
    Ok(scope.finish(value))
}

/// Independent scalar fixture preserves null, empty and nonempty ByteString forms.
fn scalar(identity: u8, payload: Option<&[u8]>) -> Vec<u8> {
    let mut wire = vec![identity];
    wire.extend(payload.map_or(-1, |bytes| bytes.len() as i32).to_le_bytes());
    wire.extend(payload.unwrap_or_default());
    wire
}

/// Unassigned scalar IDs consume their complete prescribed body and retain exact raw identity.
#[test]
fn all_reserved_scalar_ids_preserve_payload_and_do_not_become_null() -> Result<(), Box<dyn Error>> {
    let context = context()?;
    let baseline = context.allocation_budget().used_bytes();
    for identity in 26..=31 {
        for expected in [None, Some([].as_slice()), Some([0xab, 0xcd].as_slice())] {
            let wire = scalar(identity, expected);
            let value = decode(&wire, &context)?;
            let Variant::Reserved(received) = value.as_ref() else {
                return Err("reserved scalar identity disappeared".into());
            };
            assert_eq!(u8::from(received.identity()), identity);
            assert_eq!(
                value.type_id(),
                VariantTypeId::ReservedScalar(ReservedTypeId::try_from(identity)?)
            );
            assert_eq!(value.scalar_type_id(), None);
            assert_eq!(value.data_type(), None);
            assert!(!value.is_empty() && !value.is_array());
            let ReservedValue::Scalar(bytes) = received.value() else {
                return Err("scalar acquired array shape".into());
            };
            assert_eq!(bytes.value.as_deref(), expected);
            assert!(matches!(
                value.convert(VariantScalarTypeId::ByteString),
                Variant::Reserved(_)
            ));
            assert!(matches!(
                value.cast(VariantScalarTypeId::ByteString),
                Variant::Reserved(_)
            ));
            drop(value);
            assert_eq!(context.allocation_budget().used_bytes(), baseline);
            for cut in 0..wire.len() {
                assert!(decode(&wire[..cut], &context).is_err());
                assert_eq!(context.allocation_budget().used_bytes(), baseline);
            }
        }
    }
    for invalid in [0, 25, 32, 63, 255] {
        assert!(ReservedTypeId::try_from(invalid).is_err());
    }
    Ok(())
}

/// Arrays/matrices retain byte-string element cardinality, null facts and checked dimensions.
#[test]
fn all_reserved_arrays_and_matrices_preserve_native_shape() -> Result<(), Box<dyn Error>> {
    let context = context()?;
    let baseline = context.allocation_budget().used_bytes();
    for identity in 26..=31 {
        for count in [-1i32, 0] {
            let mut wire = vec![identity | 128];
            wire.extend(count.to_le_bytes());
            let value = decode(&wire, &context)?;
            let Variant::Reserved(received) = value.as_ref() else {
                return Err("empty reserved array disappeared".into());
            };
            let ReservedValue::Array {
                value: array,
                is_null,
            } = received.value()
            else {
                return Err("array became scalar".into());
            };
            assert_eq!(*is_null, count == -1);
            assert_eq!(array.len(), 0);
            assert!(value.is_array() && value.as_array().is_some() && !value.is_empty());
        }
        for matrix in [false, true] {
            let mut wire = vec![identity | 128 | if matrix { 64 } else { 0 }];
            wire.extend(2i32.to_le_bytes());
            wire.extend([2, 0, 0, 0, 0xab, 0xcd]);
            wire.extend((-1i32).to_le_bytes());
            if matrix {
                wire.extend([2i32.to_le_bytes(), 1i32.to_le_bytes(), 2i32.to_le_bytes()].concat());
            }
            let value = decode(&wire, &context)?;
            let Variant::Reserved(received) = value.as_ref() else {
                return Err("reserved array identity disappeared".into());
            };
            assert_eq!(u8::from(received.identity()), identity);
            let ReservedValue::Array {
                value: array,
                is_null,
            } = received.value()
            else {
                return Err("array became scalar".into());
            };
            assert!(!is_null);
            let Values::ByteString(values) = array.values() else {
                return Err("reserved elements changed type".into());
            };
            assert_eq!(values.len(), 2);
            assert_eq!(values[0].value.as_deref(), Some([0xab, 0xcd].as_slice()));
            assert!(values[1].value.is_none());
            assert_eq!(array.dimensions(), matrix.then_some([1, 2].as_slice()));
            assert!(
                matches!(value.type_id(), VariantTypeId::ReservedArray(id, _) if u8::from(id)==identity)
            );
            assert!(!value.is_array_of_type(VariantScalarTypeId::ByteString));
            drop(value);
            for cut in 0..wire.len() {
                assert!(decode(&wire[..cut], &context).is_err());
            }
        }
        assert_eq!(context.allocation_budget().used_bytes(), baseline);
    }
    Ok(())
}

/// A reserved value cannot steal its following DataValue status bytes or authorize output.
#[test]
fn reserved_values_keep_parent_boundaries_and_refuse_binary_output() -> Result<(), Box<dyn Error>> {
    let context = context()?;
    for identity in 26..=31 {
        let wire = scalar(identity, Some(&[0xab, 0xcd]));
        let mut parent = vec![3];
        parent.extend_from_slice(&wire);
        parent.extend(0x4000_0008u32.to_le_bytes());
        let scope = DecodeScope::new(context.allocation_budget());
        let mut input = Cursor::new(&parent);
        let value = DataValue::decode(&mut input, &context.context().with_decode_scope(&scope))?;
        assert_eq!(input.position(), parent.len() as u64);
        assert_eq!(value.status.map(|status| status.bits()), Some(0x4000_0008));
        assert!(matches!(value.value, Some(Variant::Reserved(_))));
        drop(value);
        drop(scope);
        let value = decode(&wire, &context)?;
        let mut out = vec![0xa5, 0x5a];
        assert!(BinaryEncodable::encode(value.as_ref(), &mut out, &context.context()).is_err());
        assert_eq!(out, [0xa5, 0x5a]);
        assert!(value.encode_value(&mut out, &context.context()).is_err());
        assert_eq!(out, [0xa5, 0x5a]);
    }
    Ok(())
}

/// Clones and observers keep actual payload credit; a rejected candidate cannot replace old data.
#[test]
fn reserved_payload_clones_last_observer_and_refusal_recover_original_credit(
) -> Result<(), Box<dyn Error>> {
    let context = context()?;
    let original = context.allocation_budget();
    let baseline = original.used_bytes();
    let wire = scalar(26, Some(&[0xab, 0xcd]));
    let value = decode(&wire, &context)?;
    let held = original.used_bytes();
    assert!(held > baseline);
    let native_alias = value.as_ref().clone();
    let native_cast = value.cast(VariantScalarTypeId::ByteString);
    assert_eq!(original.used_bytes(), held);
    let second = decode(&wire, &context)?;
    assert!(original.used_bytes() > held);
    drop(second);
    assert_eq!(original.used_bytes(), held);
    let foreign = ByteBudget::try_new(original.limit())?;
    assert!(
        matches!(Decoded::cloned(value.as_ref(), DecodeScope::new(&foreign)), Err(error) if error.status()==StatusCode::BadInvalidArgument)
    );
    let copy = Decoded::cloned(value.as_ref(), DecodeScope::new(original))?;
    assert_eq!(original.used_bytes(), held);
    let shared = SharedDecoded::build(DecodeScope::new(original), |scope| scope.adopt(copy))?;
    let observer = shared.clone();
    assert!(SharedDecoded::ptr_eq(&shared, &observer));
    assert!(observer.allocation_budget().is_same_domain(original));
    drop(shared);
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("admit bounded pressure")?;
    assert!(
        matches!(decode(&wire,&context),Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert!(matches!(value.as_ref(), Variant::Reserved(_)));
    drop(pressure);
    drop(value);
    assert!(original.used_bytes() > baseline);
    assert!(matches!(&*observer, Variant::Reserved(_)));
    drop(observer);
    assert!(original.used_bytes() > baseline);
    assert!(matches!(native_alias, Variant::Reserved(_)));
    drop(native_alias);
    assert!(original.used_bytes() > baseline);
    drop(native_cast);
    assert_eq!(original.used_bytes(), baseline);
    drop(decode(&wire, &context)?);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Public native decoding without an outer scope still retains the context's original payload domain.
#[test]
fn reserved_native_alias_outlives_decoder_context_without_detaching_payload_credit(
) -> Result<(), Box<dyn Error>> {
    let context = context()?;
    let original = context.allocation_budget().clone();
    let baseline = original.used_bytes();
    let wire = scalar(31, Some(&[0xab, 0xcd]));
    let mut stream = Cursor::new(&wire);
    let value = Variant::decode(&mut stream, &context.context())?;
    assert_eq!(stream.position(), wire.len() as u64);
    assert!(original.used_bytes() > baseline);
    let alias = value.clone();
    drop(value);
    drop(context);
    assert!(original.used_bytes() > baseline);
    let Variant::Reserved(value) = &alias else {
        return Err("native alias lost identity".into());
    };
    assert_eq!(u8::from(value.identity()), 31);
    let ReservedValue::Scalar(value) = value.value() else {
        return Err("native alias changed shape".into());
    };
    assert_eq!(value.as_ref(), [0xab, 0xcd]);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Invalid IDs, lengths and dimension flags fail without hiding following input as a null value.
#[test]
fn reserved_and_unknown_type_boundaries_reject_invalid_shapes() -> Result<(), Box<dyn Error>> {
    let context = context()?;
    let original = context.allocation_budget();
    let baseline = original.used_bytes();
    for wire in [
        vec![32],
        vec![63],
        vec![26 | 64, 0, 0, 0, 0],
        vec![26 | 128, 0xfe, 0xff, 0xff, 0xff],
        vec![26 | 192, 0, 0, 0, 0],
        vec![26, 33, 0, 0, 0],
        vec![26 | 128, 5, 0, 0, 0],
    ] {
        assert!(decode(&wire, &context).is_err());
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

/// JSON cannot emit an unassigned type ID or silently turn the value into a known ByteString.
#[cfg(feature = "json")]
#[test]
fn reserved_json_encoding_refuses_before_output() -> Result<(), Box<dyn Error>> {
    let context = context()?;
    let value = decode(&scalar(26, Some(&[0xab, 0xcd])), &context)?;
    let mut output: Vec<u8> = vec![0xa5, 0x5a];
    {
        let mut writer =
            struson::writer::JsonStreamWriter::new(&mut output as &mut dyn std::io::Write);
        assert!(crate::json::JsonEncodable::encode(
            value.as_ref(),
            &mut writer,
            &context.context()
        )
        .is_err());
    }
    assert_eq!(output, [0xa5, 0x5a]);
    Ok(())
}

/// XML cannot invent a schema name for an unassigned binary built-in ID.
#[cfg(feature = "xml")]
#[test]
fn reserved_xml_encoding_refuses_before_output() -> Result<(), Box<dyn Error>> {
    let context = context()?;
    let value = decode(&scalar(26, Some(&[0xab, 0xcd])), &context)?;
    let mut output: Vec<u8> = vec![0xa5, 0x5a];
    {
        let mut writer = opcua_xml::encoding::writer::XmlStreamWriter::new(
            &mut output as &mut dyn std::io::Write,
        );
        assert!(crate::xml::encoding::XmlEncodable::encode(
            value.as_ref(),
            &mut writer,
            &context.context()
        )
        .is_err());
    }
    assert_eq!(output, [0xa5, 0x5a]);
    Ok(())
}
