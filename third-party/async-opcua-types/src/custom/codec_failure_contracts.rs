//! Unsupported metadata cannot panic, consume input, or emit an output prefix.

use super::{tests::make_type_tree, DynamicStructure, DynamicTypeLoader};
#[cfg(feature = "json")]
use crate::json::{JsonEncodable, JsonStreamReader, JsonStreamWriter};
#[cfg(feature = "xml")]
use crate::xml::encoding::XmlEncodable;
use crate::{
    custom::{DataTypeTree, EncodingIds, StructTypeInfo, TypeInfo},
    namespaces::NamespaceMap,
    BinaryEncodable, ContextOwned, DataTypeId, DecodingOptions, NodeId, StatusCode,
    StructureDefinition, StructureType, TypeLoaderCollection, Variant,
};
use ng_gateway_runtime::admission::ByteBudget;
#[cfg(any(feature = "json", feature = "xml"))]
use std::io::{Read, Write};
use std::{error::Error, io::Cursor};

const UNSUPPORTED: [StructureType; 2] = [
    StructureType::StructureWithSubtypedValues,
    StructureType::UnionWithSubtypedValues,
];

struct Fixture {
    context: ContextOwned,
    definition: StructTypeInfo,
    tree: DataTypeTree,
    budget: ByteBudget,
}
impl Fixture {
    fn new(kind: StructureType) -> Result<Self, Box<dyn Error>> {
        let mut builder = make_type_tree();
        let budget = builder.parent_ids().allocation_budget().clone();
        let mut namespaces = NamespaceMap::new(budget.clone());
        let namespace = namespaces.add_namespace("urn:ng-gateway:codec-failure-contract")?;
        let type_id = NodeId::new(namespace, 7001);
        builder = builder.add_parent(&type_id, &DataTypeId::Structure.into())?;
        let binary_id = NodeId::new(namespace, 7002);
        let metadata = crate::fixtures::structure_info(
            &(StructureDefinition {
                default_encoding_id: binary_id.clone(),
                base_data_type: DataTypeId::Structure.into(),
                structure_type: kind,
                fields: Some(Vec::new()),
            }),
            "UnsupportedCodecContract",
            Some(EncodingIds {
                binary_id,
                json_id: NodeId::new(namespace, 7003),
                xml_id: NodeId::new(namespace, 7004),
            }),
            false,
            &type_id,
            builder.parent_ids(),
        )?;
        let TypeInfo::Struct(definition) = &metadata else {
            return Err("missing real unsupported structure metadata".into());
        };
        let definition = definition.clone();
        builder = builder.add_type(&type_id, metadata)?;
        let tree = builder.finish()?;
        let context = ContextOwned::new(
            namespaces,
            TypeLoaderCollection::new_empty(),
            DecodingOptions::test(),
        );
        Ok(Self {
            context,
            definition,
            tree,
            budget,
        })
    }

    fn internal_value(&self) -> DynamicStructure {
        // Model an invalid internal value so every codec guards its own boundary.
        DynamicStructure {
            type_def: self.definition.clone(),
            discriminant: 0,
            type_tree: self.tree.clone(),
            data: Vec::new(),
        }
    }
}

#[test]
fn unsupported_codec_binary_encode_rejects_without_prefix_or_panic() -> Result<(), Box<dyn Error>> {
    for kind in UNSUPPORTED {
        let fixture = Fixture::new(kind)?;
        let baseline = fixture.budget.used_bytes();
        let value = fixture.internal_value();
        let context = fixture.context.context();
        assert_eq!(value.byte_len(&context), 0);
        let mut output = b"retained-prefix".to_vec();
        assert!(
            matches!(BinaryEncodable::encode(&value,&mut output,&context),Err(error) if error.status()==StatusCode::BadEncodingError)
        );
        assert_eq!(output, b"retained-prefix");
        assert_eq!(fixture.budget.used_bytes(), baseline);
    }
    Ok(())
}

#[test]
fn unsupported_codec_binary_decode_preserves_input_and_original_owner() -> Result<(), Box<dyn Error>>
{
    for kind in UNSUPPORTED {
        let fixture = Fixture::new(kind)?;
        let baseline = fixture.budget.used_bytes();
        let loader = DynamicTypeLoader::new(fixture.tree.clone());
        let mut input = Cursor::new(b"unread payload");
        let result =
            loader.decode_type_inner(&mut input, &fixture.context.context(), &fixture.definition);
        assert!(matches!(result,Err(error) if error.status()==StatusCode::BadDecodingError));
        assert_eq!(input.position(), 0);
        assert_eq!(fixture.budget.used_bytes(), baseline);
    }
    Ok(())
}

#[test]
fn unsupported_codec_public_construction_remains_typed_and_owner_safe() -> Result<(), Box<dyn Error>>
{
    for kind in UNSUPPORTED {
        let fixture = Fixture::new(kind)?;
        let baseline = fixture.budget.used_bytes();
        assert!(
            matches!(DynamicStructure::new_struct(fixture.definition.clone(),fixture.tree.clone(),Vec::new()),Err(error) if error.status()==StatusCode::BadNotSupported)
        );
        assert!(
            matches!(DynamicStructure::new_union(fixture.definition.clone(),fixture.tree.clone(),Variant::Empty,1),Err(error) if error.status()==StatusCode::BadNotSupported)
        );
        assert!(
            matches!(DynamicStructure::new_null_union(fixture.definition.clone(),fixture.tree.clone()),Err(error) if error.status()==StatusCode::BadNotSupported)
        );
        assert_eq!(fixture.budget.used_bytes(), baseline);
    }
    Ok(())
}

#[cfg(feature = "json")]
#[test]
fn unsupported_codec_json_encode_rejects_without_prefix_or_panic() -> Result<(), Box<dyn Error>> {
    for kind in UNSUPPORTED {
        let fixture = Fixture::new(kind)?;
        let baseline = fixture.budget.used_bytes();
        let mut output = b"retained-prefix".to_vec();
        {
            let mut writer = JsonStreamWriter::new(&mut output as &mut dyn Write);
            let result = JsonEncodable::encode(
                &fixture.internal_value(),
                &mut writer,
                &fixture.context.context(),
            );
            assert!(matches!(result,Err(error) if error.status()==StatusCode::BadEncodingError));
        }
        assert_eq!(output, b"retained-prefix");
        assert_eq!(fixture.budget.used_bytes(), baseline);
    }
    Ok(())
}

#[cfg(feature = "json")]
#[test]
fn unsupported_codec_json_decode_preserves_input_and_original_owner() -> Result<(), Box<dyn Error>>
{
    for kind in UNSUPPORTED {
        let fixture = Fixture::new(kind)?;
        let baseline = fixture.budget.used_bytes();
        let loader = DynamicTypeLoader::new(fixture.tree.clone());
        let mut input = Cursor::new(b"unread payload");
        {
            let mut reader = JsonStreamReader::new(&mut input as &mut dyn Read);
            let result = loader.json_decode_type_inner(
                &mut reader,
                &fixture.context.context(),
                &fixture.definition,
            );
            assert!(matches!(result,Err(error) if error.status()==StatusCode::BadDecodingError));
        }
        assert_eq!(input.position(), 0);
        assert_eq!(fixture.budget.used_bytes(), baseline);
    }
    Ok(())
}

#[cfg(feature = "xml")]
#[test]
fn unsupported_codec_xml_encode_rejects_without_prefix_or_panic() -> Result<(), Box<dyn Error>> {
    for kind in UNSUPPORTED {
        let fixture = Fixture::new(kind)?;
        let baseline = fixture.budget.used_bytes();
        let mut output = b"retained-prefix".to_vec();
        {
            let mut writer =
                opcua_xml::encoding::writer::XmlStreamWriter::new(&mut output as &mut dyn Write);
            let result = XmlEncodable::encode(
                &fixture.internal_value(),
                &mut writer,
                &fixture.context.context(),
            );
            assert!(matches!(result,Err(error) if error.status()==StatusCode::BadEncodingError));
        }
        assert_eq!(output, b"retained-prefix");
        assert_eq!(fixture.budget.used_bytes(), baseline);
    }
    Ok(())
}

#[cfg(feature = "xml")]
#[test]
fn unsupported_codec_xml_decode_preserves_input_and_original_owner() -> Result<(), Box<dyn Error>> {
    for kind in UNSUPPORTED {
        let fixture = Fixture::new(kind)?;
        let baseline = fixture.budget.used_bytes();
        let loader = DynamicTypeLoader::new(fixture.tree.clone());
        let mut input = Cursor::new(b"unread payload");
        {
            let mut reader =
                opcua_xml::encoding::reader::XmlStreamReader::new(&mut input as &mut dyn Read);
            let result = loader.xml_decode_type_inner(
                &mut reader,
                &fixture.context.context(),
                &fixture.definition,
            );
            assert!(matches!(result,Err(error) if error.status()==StatusCode::BadDecodingError));
        }
        assert_eq!(input.position(), 0);
        assert_eq!(fixture.budget.used_bytes(), baseline);
    }
    Ok(())
}
