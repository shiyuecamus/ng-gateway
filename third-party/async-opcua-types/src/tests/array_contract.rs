use crate::array::values::Values;
use crate::{Array, BinaryDecodable, BinaryEncodable, ContextOwned, Variant};
use std::io::Cursor;

#[test]
fn a_zero_length_one_dimensional_array_does_not_acquire_matrix_dimensions(
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    for length in [0_i32, -1] {
        let mut wire = vec![0x81];
        wire.extend_from_slice(&length.to_le_bytes());
        let value = Variant::decode(&mut Cursor::new(&wire), &ctx)?;
        let mut encoded = Vec::new();
        value.encode(&mut encoded, &ctx)?;
        assert_eq!(
            encoded[0] & 0x40,
            0,
            "empty array acquired an invalid matrix-dimensions field: {encoded:?}"
        );
    }
    Ok(())
}

#[test]
fn a_dimensions_flag_without_its_length_is_not_accepted() {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let wire = [0xc1, 0, 0, 0, 0];
    assert!(
        Variant::decode(&mut Cursor::new(wire), &ctx).is_err(),
        "Variant accepted dimensions flag without any dimensions encoding"
    );
}

#[test]
fn a_variant_containing_a_scalar_variant_is_rejected() {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let wire = [24, 6, 42, 0, 0, 0];
    assert!(
        Variant::decode(&mut Cursor::new(wire), &ctx).is_err(),
        "Variant accepted a scalar Variant instead of an array of Variants"
    );
}

#[test]
fn variant_arrays_retain_each_actual_element_without_a_scalar_wrapper(
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let value = Variant::from(vec![
        Variant::Int32(42),
        Variant::Boolean(false),
        Variant::Empty,
    ]);
    let mut output = Vec::new();
    value.encode(&mut output, &context.context())?;
    assert_eq!(
        Variant::decode(&mut Cursor::new(output), &context.context())?,
        value
    );
    Ok(())
}

#[test]
fn semantic_shape_and_variant_wire_presence_have_distinct_empty_rules(
) -> Result<(), Box<dyn std::error::Error>> {
    for dimensions in [vec![], vec![1], vec![u32::MAX; 3]] {
        assert!(Array::try_from((Values::Boolean(Vec::new()), dimensions)).is_err());
    }
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let empty = Variant::from(Array::try_from((Values::Boolean(Vec::new()), vec![0, 2]))?);
    let mut output = Vec::new();
    empty.encode(&mut output, &context.context())?;
    assert_eq!(output, [0x81, 0, 0, 0, 0]);
    let valid = Variant::from(Array::try_from((
        Values::Boolean(vec![false; 4]),
        vec![2, 2],
    ))?);
    output.clear();
    valid.encode(&mut output, &context.context())?;
    assert_eq!(
        Variant::decode(&mut Cursor::new(output), &context.context())?,
        valid
    );
    Ok(())
}

#[test]
fn legal_nested_data_values_obey_the_shared_depth_budget() {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions {
            decoding_depth_gauge: std::borrow::Cow::Owned(crate::DepthGauge::new(2)),
            ..Default::default()
        },
    );
    let ctx = context.context();
    let shallow = [23, 1, 23, 1, 6, 42, 0, 0, 0];
    let deep = [23, 1, 23, 1, 23, 1, 6, 42, 0, 0, 0];
    assert!(Variant::decode(&mut Cursor::new(shallow), &ctx).is_ok());
    assert!(
        Variant::decode(&mut Cursor::new(deep), &ctx).is_err(),
        "legal nested DataValue bypassed the configured depth budget"
    );
    assert!(Variant::decode(&mut Cursor::new(shallow), &ctx).is_ok());
}

#[test]
fn legal_nested_diagnostics_obey_the_shared_depth_budget() {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions {
            decoding_depth_gauge: std::borrow::Cow::Owned(crate::DepthGauge::new(2)),
            ..Default::default()
        },
    );
    let ctx = context.context();
    assert!(crate::DiagnosticInfo::decode(&mut Cursor::new([64, 0]), &ctx).is_ok());
    assert!(
        crate::DiagnosticInfo::decode(&mut Cursor::new([64, 64, 0]), &ctx).is_err(),
        "nested DiagnosticInfo bypassed the configured depth budget"
    );
    assert!(crate::DiagnosticInfo::decode(&mut Cursor::new([64, 0]), &ctx).is_ok());
}
