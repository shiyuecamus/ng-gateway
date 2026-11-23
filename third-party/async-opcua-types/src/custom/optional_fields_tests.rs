//! Cached Binary optional layouts retain real metadata ownership and exact wire behavior.

use super::{tests::make_type_tree, DynamicStructure, DynamicTypeLoader};
use crate::{
    custom::{DataTypeTree, EncodingIds, StructTypeInfo, TypeInfo},
    namespaces::NamespaceMap,
    BinaryEncodable, ContextOwned, DataTypeId, DecodingOptions, NodeId, StatusCode,
    StructureDefinition, StructureField, StructureType, TypeLoaderCollection, Variant,
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{error::Error, io::Cursor};

struct OptionalFixture {
    context: ContextOwned,
    definition: StructTypeInfo,
    tree: DataTypeTree,
    budget: ByteBudget,
    binary_id: NodeId,
}
impl OptionalFixture {
    fn new(count: usize) -> Result<Self, Box<dyn Error>> {
        let mut builder = make_type_tree();
        let budget = builder.parent_ids().allocation_budget().clone();
        let mut namespaces = NamespaceMap::new(budget.clone());
        let namespace = namespaces.add_namespace("urn:ng-gateway:optional-wire-review")?;
        let type_id = NodeId::new(namespace, 5001);
        let binary_id = NodeId::new(namespace, 5002);
        builder = builder.add_parent(&type_id, &DataTypeId::Structure.into())?;
        let fields = (0..count)
            .map(|index| StructureField {
                name: format!("field_{index}").into(),
                data_type: DataTypeId::Int32.into(),
                value_rank: -1,
                is_optional: true,
                ..Default::default()
            })
            .collect();
        let metadata = crate::fixtures::structure_info(
            &(StructureDefinition {
                default_encoding_id: binary_id.clone(),
                base_data_type: DataTypeId::Structure.into(),
                structure_type: StructureType::StructureWithOptionalFields,
                fields: Some(fields),
            }),
            "OptionalWireContract",
            Some(EncodingIds {
                binary_id: binary_id.clone(),
                json_id: NodeId::new(namespace, 5003),
                xml_id: NodeId::new(namespace, 5004),
            }),
            false,
            &type_id,
            builder.parent_ids(),
        )?;
        let TypeInfo::Struct(definition) = &metadata else {
            return Err("missing actual struct metadata".into());
        };
        let definition = definition.clone();
        builder = builder.add_type(&type_id, metadata)?;
        let tree = builder.finish()?;
        let mut loaders = TypeLoaderCollection::new_empty();
        loaders.add_type_loader(DynamicTypeLoader::new(tree.clone()));
        let context = ContextOwned::new(namespaces, loaders, DecodingOptions::test());
        Ok(Self {
            context,
            definition,
            tree,
            budget,
            binary_id,
        })
    }
}

#[test]
fn dynamic_unassigned_bits_reject_before_value_publication_and_keep_original_metadata(
) -> Result<(), Box<dyn Error>> {
    let fixture = OptionalFixture::new(1)?;
    let baseline = fixture.budget.used_bytes();
    for mask in [2u32, 0x80000000, 0xffffffff] {
        let bytes = mask.to_le_bytes();
        let mut input = Cursor::new(bytes);
        let result =
            fixture
                .context
                .context()
                .load_from_binary(&fixture.binary_id, &mut input, Some(4));
        assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
        assert_eq!(input.position(), 4);
        assert_eq!(fixture.budget.used_bytes(), baseline);
        assert_eq!(fixture.definition.fields.len(), 1);
    }
    Ok(())
}

#[test]
fn dynamic_thirty_second_bit_matches_exact_wire_and_roundtrips() -> Result<(), Box<dyn Error>> {
    let fixture = OptionalFixture::new(32)?;
    let mut values = vec![Variant::Empty; 32];
    values[31] = Variant::from(42i32);
    let value =
        DynamicStructure::new_struct(fixture.definition.clone(), fixture.tree.clone(), values)?;
    let context = fixture.context.context();
    let mut encoded = Vec::new();
    value.encode(&mut encoded, &context)?;
    assert_eq!(encoded, [0, 0, 0, 128, 42, 0, 0, 0]);
    assert_eq!(value.byte_len(&context), encoded.len());
    let mut input = Cursor::new(encoded.as_slice());
    let decoded = context.load_from_binary(&fixture.binary_id, &mut input, Some(encoded.len()))?;
    let dynamic = decoded
        .inner_as::<DynamicStructure>()
        .ok_or("wrong actual decoded type")?;
    assert_eq!(dynamic.get_field(31), Some(&Variant::from(42i32)));
    assert_eq!(dynamic.get_field(0), Some(&Variant::Empty));
    assert_eq!(input.position(), encoded.len() as u64);
    let mut repeated = Vec::new();
    dynamic.encode(&mut repeated, &context)?;
    assert_eq!(repeated, encoded);
    Ok(())
}

#[test]
fn wider_metadata_does_not_become_binary_output_or_partial_success() -> Result<(), Box<dyn Error>> {
    let fixture = OptionalFixture::new(33)?;
    assert_eq!(fixture.definition.fields.len(), 33);
    let value = DynamicStructure::new_struct(
        fixture.definition.clone(),
        fixture.tree.clone(),
        vec![Variant::Empty; 33],
    )?;
    let context = fixture.context.context();
    let mut output = Vec::new();
    let result = value.encode(&mut output, &context);
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadEncodingError));
    assert!(output.is_empty());
    let mut input = Cursor::new([0, 0, 0, 0]);
    let result = context.load_from_binary(&fixture.binary_id, &mut input, Some(4));
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
    assert_eq!(input.position(), 0);
    Ok(())
}
