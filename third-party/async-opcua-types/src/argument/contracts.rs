//! Part3 exact dimensions, canonical null and original-scope failure boundaries.

#[cfg(feature = "json")]
use crate::json::{JsonDecodable, JsonEncodable, JsonStreamReader, JsonStreamWriter};
#[cfg(feature = "xml")]
use crate::xml::encoding::XmlEncodable;
use crate::{
    admission::DecodeScope, argument::Argument, BinaryDecodable, BinaryEncodable, ContextOwned,
    StatusCode,
};
#[cfg(feature = "json")]
use std::io::Read;
#[cfg(any(feature = "json", feature = "xml"))]
use std::io::Write;
use std::{error::Error, io::Cursor};

fn value(rank: i32, dimensions: Option<Vec<u32>>) -> Argument {
    Argument {
        value_rank: rank,
        array_dimensions: dimensions,
        ..Default::default()
    }
}
fn invalid_shapes() -> [(i32, Option<Vec<u32>>); 6] {
    [
        (-4, None),
        (-1, Some(vec![1])),
        (0, Some(vec![1])),
        (1, None),
        (2, Some(vec![1])),
        (1, Some(vec![1, 2])),
    ]
}
fn wire(rank: i32, count: i32, dimensions: &[u32]) -> Vec<u8> {
    // Null String, two-byte null NodeId, rank, signed array count, extents, null LocalizedText.
    let mut bytes = vec![255, 255, 255, 255, 0, 0];
    bytes.extend_from_slice(&rank.to_le_bytes());
    bytes.extend_from_slice(&count.to_le_bytes());
    for extent in dimensions {
        bytes.extend_from_slice(&extent.to_le_bytes());
    }
    bytes.push(0);
    bytes
}

#[test]
fn argument_contract_binary_encode_rejects_shape_before_prefix() -> Result<(), Box<dyn Error>> {
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = owned.context();
    for (rank, dimensions) in invalid_shapes() {
        let argument = value(rank, dimensions);
        let mut output = b"retained-prefix".to_vec();
        assert_eq!(argument.byte_len(&ctx), 0);
        assert!(
            matches!(BinaryEncodable::encode(&argument,&mut output,&ctx),Err(error)if error.status()==StatusCode::BadEncodingError)
        );
        assert_eq!(output, b"retained-prefix");
    }
    Ok(())
}

#[test]
fn argument_contract_binary_decode_rejects_before_dimension_elements() -> Result<(), Box<dyn Error>>
{
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    for (rank, count) in [(-4, -1), (-1, 1), (0, 1), (1, -1), (1, 0), (2, 1), (1, 2)] {
        let scope = DecodeScope::new(owned.allocation_budget());
        let ctx = owned.context();
        let ctx = ctx.with_decode_scope(&scope);
        let mut input = Cursor::new(wire(rank, count, &[0, 0]));
        let result = <Argument as BinaryDecodable>::decode(&mut input, &ctx);
        assert!(
            matches!(result,Err(error)if error.status()==StatusCode::BadDecodingError),
            "rank={rank} count={count}"
        );
        assert!(
            input.position() <= 14,
            "dimension elements consumed before rejecting rank={rank} count={count}"
        );
    }
    Ok(())
}

#[test]
fn argument_contract_binary_null_empty_are_equal_and_canonical() -> Result<(), Box<dyn Error>> {
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = owned.context();
    for rank in [-3, -2, -1, 0] {
        let null = value(rank, None);
        let empty = value(rank, Some(Vec::new()));
        assert_eq!(null, empty);
        for argument in [null, empty] {
            let mut encoded = Vec::new();
            BinaryEncodable::encode(&argument, &mut encoded, &ctx)?;
            assert_eq!(encoded, wire(rank, -1, &[]));
            assert_eq!(argument.byte_len(&ctx), encoded.len());
            for count in [-1, 0] {
                let parsed = <Argument as BinaryDecodable>::decode(
                    &mut Cursor::new(wire(rank, count, &[])),
                    &ctx,
                )?;
                assert!(parsed.array_dimensions.is_none());
                assert_eq!(argument, parsed);
            }
        }
    }
    Ok(())
}

#[test]
fn argument_contract_rank_limit_precedes_dimension_allocation() -> Result<(), Box<dyn Error>> {
    let mut owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    owned.options_mut().max_array_length = 1;
    let scope = DecodeScope::new(owned.allocation_budget());
    let ctx = owned.context();
    let ctx = ctx.with_decode_scope(&scope);
    let baseline = owned.allocation_budget().used_bytes();
    let mut input = Cursor::new(wire(i32::MAX, -1, &[]));
    assert!(
        matches!(<Argument as BinaryDecodable>::decode(&mut input,&ctx),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(input.position(), 10);
    assert_eq!(owned.allocation_budget().used_bytes(), baseline);
    Ok(())
}

#[test]
fn argument_contract_nonempty_dimensions_require_original_scope() -> Result<(), Box<dyn Error>> {
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = owned.context();
    let mut input = Cursor::new(wire(1, 1, &[0]));
    assert!(
        matches!(<Argument as BinaryDecodable>::decode(&mut input,&ctx),Err(error)if error.status()==StatusCode::BadInvalidArgument)
    );
    assert_eq!(input.position(), 14);
    Ok(())
}

#[cfg(feature = "json")]
#[test]
fn argument_contract_json_encode_rejects_shape_before_prefix() -> Result<(), Box<dyn Error>> {
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = owned.context();
    for (rank, dimensions) in invalid_shapes() {
        let mut output = b"retained-prefix".to_vec();
        {
            let mut writer = JsonStreamWriter::new(&mut output as &mut dyn Write);
            assert!(
                matches!(JsonEncodable::encode(&value(rank,dimensions),&mut writer,&ctx),Err(error)if error.status()==StatusCode::BadEncodingError)
            );
        }
        assert_eq!(output, b"retained-prefix");
    }
    Ok(())
}

#[cfg(feature = "json")]
#[test]
fn argument_contract_json_decode_rejects_shape_and_duplicate_fields() -> Result<(), Box<dyn Error>>
{
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    for source in [
        r#"{"ValueRank":1,"ArrayDimensions":null}"#,
        r#"{"ValueRank":2,"ArrayDimensions":[3]}"#,
        r#"{"ValueRank":-1,"ArrayDimensions":[3]}"#,
        r#"{"ValueRank":1,"ValueRank":1,"ArrayDimensions":[3]}"#,
    ] {
        let scope = DecodeScope::new(owned.allocation_budget());
        let ctx = owned.context();
        let ctx = ctx.with_decode_scope(&scope);
        let mut bytes = source.as_bytes();
        let mut reader = JsonStreamReader::new(&mut bytes as &mut dyn Read);
        assert!(
            matches!(<Argument as JsonDecodable>::decode(&mut reader,&ctx),Err(error)if error.status()==StatusCode::BadDecodingError),
            "{source}"
        );
    }
    Ok(())
}

#[cfg(feature = "xml")]
#[test]
fn argument_contract_xml_encode_rejects_shape_before_prefix() -> Result<(), Box<dyn Error>> {
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = owned.context();
    for (rank, dimensions) in invalid_shapes() {
        let mut output = b"retained-prefix".to_vec();
        {
            let mut writer =
                opcua_xml::encoding::writer::XmlStreamWriter::new(&mut output as &mut dyn Write);
            assert!(
                matches!(XmlEncodable::encode(&value(rank,dimensions),&mut writer,&ctx),Err(error)if error.status()==StatusCode::BadEncodingError)
            );
        }
        assert_eq!(output, b"retained-prefix");
    }
    Ok(())
}

#[cfg(feature = "xml")]
#[test]
fn argument_contract_xml_decode_rejects_shape_and_duplicate_fields() -> Result<(), Box<dyn Error>> {
    let owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    for source in ["<ValueRank>1</ValueRank>","<ValueRank>2</ValueRank><ArrayDimensions><UInt32>3</UInt32></ArrayDimensions>","<ValueRank>-1</ValueRank><ArrayDimensions><UInt32>3</UInt32></ArrayDimensions>","<ValueRank>1</ValueRank><ValueRank>1</ValueRank><ArrayDimensions><UInt32>3</UInt32></ArrayDimensions>"] {
        let scope=DecodeScope::new(owned.allocation_budget());let ctx=owned.context();let ctx=ctx.with_decode_scope(&scope);

        assert!(matches!(crate::fixtures::decode_xml_body::<Argument>(source.as_bytes(),&ctx),Err(error)if error.status()==StatusCode::BadDecodingError),"{source}");
    }
    Ok(())
}

#[test]
fn dimension_growth_refusal_keeps_old_contents_and_recovers() -> Result<(), Box<dyn Error>> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(48).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let scope = DecodeScope::new(&budget);
    let ctx = context.context();
    let ctx = ctx.with_decode_scope(&scope);
    let mut dimensions = super::dimensions::DimensionBuffer::new(&ctx)?;
    for value in 1..=4 {
        dimensions.decode_push(64, || Ok(value))?;
    }
    assert_eq!(
        budget.used_bytes(),
        16 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    let mut blocker = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(blocker.grow(1));
    let called = std::cell::Cell::new(false);
    let rejected = dimensions.decode_push(64, || {
        called.set(true);
        Ok(5)
    });
    assert!(matches!(rejected,Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded));
    assert!(!called.get());
    assert_eq!(dimensions.len(), 4);
    assert_eq!(
        budget.used_bytes(),
        17 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(blocker);
    dimensions.decode_push(64, || {
        called.set(true);
        Ok(5)
    })?;
    assert!(called.get());
    assert_eq!(
        budget.used_bytes(),
        32 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    let values = dimensions.finish(&ctx)?;
    let owned = scope.finish(values);
    assert_eq!(owned.as_slice(), [1, 2, 3, 4, 5]);
    assert_eq!(owned.capacity(), 8);
    assert_eq!(
        budget.used_bytes(),
        32 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(owned);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn dimension_count_refusal_precedes_the_element_decoder() -> Result<(), Box<dyn Error>> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(1024).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let scope = DecodeScope::new(&budget);
    let ctx = context.context();
    let ctx = ctx.with_decode_scope(&scope);
    let mut dimensions = super::dimensions::DimensionBuffer::new(&ctx)?;
    dimensions.decode_push(2, || Ok(1))?;
    dimensions.decode_push(2, || Ok(2))?;
    let called = std::cell::Cell::new(false);
    assert!(
        matches!(dimensions.decode_push(2,||{called.set(true);Ok(3)}),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert!(!called.get());
    assert_eq!(dimensions.len(), 2);
    let values = dimensions.finish(&ctx)?;
    let owned = scope.finish(values);
    assert_eq!(owned.as_slice(), [1, 2]);
    assert_eq!(
        budget.used_bytes(),
        8 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(owned);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[cfg(feature = "json")]
#[test]
fn argument_json_unordered_peak_rejection_preserves_old_value_and_last_owner(
) -> Result<(), Box<dyn Error>> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(64).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let parse = |source: &str, scope: &DecodeScope| -> crate::EncodingResult<Argument> {
        let ctx = context.context();
        let ctx = ctx.with_decode_scope(scope);
        let mut bytes = source.as_bytes();
        let mut reader = JsonStreamReader::new(&mut bytes as &mut dyn Read);
        <Argument as JsonDecodable>::decode(&mut reader, &ctx)
    };
    let old_scope = DecodeScope::new(&budget);
    let old = parse(r#"{"ValueRank":4,"ArrayDimensions":[9,9,9,9]}"#, &old_scope)?;
    let old = old_scope.finish(old);
    assert_eq!(
        budget.used_bytes(),
        16 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    let mut blocker = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(blocker.grow(1));
    let source = r#"{"ArrayDimensions":[1,2,3,4,5],"ValueRank":5}"#;
    let rejected_scope = DecodeScope::new(&budget);
    assert!(
        matches!(parse(source,&rejected_scope),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(
        old.array_dimensions.as_deref(),
        Some([9, 9, 9, 9].as_slice())
    );
    assert_eq!(
        budget.used_bytes(),
        17 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(blocker);
    drop(rejected_scope);
    let next_scope = DecodeScope::new(&budget);
    let next = parse(source, &next_scope)?;
    let next = next_scope.finish(next);
    assert_eq!(
        next.array_dimensions.as_deref(),
        Some([1, 2, 3, 4, 5].as_slice())
    );
    assert_eq!(
        budget.used_bytes(),
        48 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(next);
    assert_eq!(
        budget.used_bytes(),
        16 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(old);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[cfg(feature = "xml")]
#[test]
fn argument_xml_empty_extents_and_unordered_fields_keep_original_credit(
) -> Result<(), Box<dyn Error>> {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(64).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let mut context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let scope = DecodeScope::new(&budget);
    let ctx = context.context();
    let ctx = ctx.with_decode_scope(&scope);
    let bytes =
        b"<ArrayDimensions><UInt32/><UInt32>3</UInt32></ArrayDimensions><ValueRank>2</ValueRank>"
            .as_slice();
    let value = crate::fixtures::decode_xml_body::<Argument>(bytes, &ctx)?;
    let owned = scope.finish(value);
    assert_eq!(owned.array_dimensions.as_deref(), Some([0, 3].as_slice()));
    assert_eq!(
        budget.used_bytes(),
        16 + ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    drop(owned);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    context.options_mut().max_array_length = 1;
    let scope = DecodeScope::new(&budget);
    let ctx = context.context();
    let ctx = ctx.with_decode_scope(&scope);
    let bytes =
        b"<ArrayDimensions><UInt32/><UInt32/></ArrayDimensions><ValueRank>2</ValueRank>".as_slice();
    assert!(
        matches!(crate::fixtures::decode_xml_body::<Argument>(bytes,&ctx),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[cfg(any(feature = "json", feature = "xml"))]
#[test]
fn argument_text_null_empty_dimensions_have_one_canonical_absence() -> Result<(), Box<dyn Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    for rank in [-3, -2, -1, 0] {
        for dimensions in [None, Some(Vec::new())] {
            let argument = value(rank, dimensions);
            #[cfg(feature = "json")]
            {
                let mut bytes = Vec::new();
                let mut writer = JsonStreamWriter::new(&mut bytes as &mut dyn Write);
                JsonEncodable::encode(&argument, &mut writer, &ctx)?;
                crate::json::JsonWriter::finish_document(writer)?;
                let data: serde_json::Value = serde_json::from_slice(&bytes)?;
                assert!(data.get("ArrayDimensions").is_none());
                let mut bytes = bytes.as_slice();
                let mut reader = JsonStreamReader::new(&mut bytes as &mut dyn Read);
                let decoded = <Argument as JsonDecodable>::decode(&mut reader, &ctx)?;
                assert_eq!(argument, decoded);
                assert!(decoded.array_dimensions.is_none());
            }
            #[cfg(feature = "xml")]
            {
                let mut bytes = Vec::new();
                let mut writer =
                    opcua_xml::encoding::writer::XmlStreamWriter::new(&mut bytes as &mut dyn Write);
                XmlEncodable::encode(&argument, &mut writer, &ctx)?;
                assert!(!std::str::from_utf8(&bytes)?.contains("ArrayDimensions"));
                let decoded = crate::fixtures::decode_xml_body::<Argument>(&bytes, &ctx)?;
                assert_eq!(argument, decoded);
                assert!(decoded.array_dimensions.is_none());
            }
        }
    }
    Ok(())
}
