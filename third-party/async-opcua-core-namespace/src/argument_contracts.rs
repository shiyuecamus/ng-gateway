//! Inspect actual Value attributes, including scalar, array and valueless template nodes.
use crate::namespace::CoreNamespace;
use opcua_nodes::import::NodeSetImport;
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{
    admission::DecodeScope,
    argument::Argument,
    array::values::Values,
    namespaces::{mapper::NodeSetNamespaceMapper, NamespaceMap},
    numeric_range::NumericRange,
    AttributeId, BinaryDecodable, BinaryEncodable, Context, DataEncoding, DecodingOptions,
    TimestampsToReturn, TypeLoaderCollection, Variant,
};
use std::{error::Error, io::Cursor};

#[test]
fn every_materialized_core_argument_roundtrips_with_exact_shape_and_original_owner(
) -> Result<(), Box<dyn Error>> {
    let mut namespaces = NamespaceMap::try_default().expect("test namespace root admission");
    let mapper = NodeSetNamespaceMapper::new(&mut namespaces);
    let loaders = TypeLoaderCollection::new();
    let context = Context::new(mapper.namespaces(), &loaders, DecodingOptions::default());
    let mut arguments = 0;
    let mut arrays = 0;
    let mut check = |value: &ExtensionObject| -> Result<(), Box<dyn Error>> {
        let Some(argument) = value.inner_as::<Argument>() else {
            return Ok(());
        };
        let mut wire = Vec::new();
        argument.encode(&mut wire, &context)?;
        assert_eq!(wire.len(), argument.byte_len(&context));
        let baseline = context.namespaces().allocation_budget().used_bytes();
        let scope = DecodeScope::new(context.namespaces().allocation_budget());
        let ctx = context.with_decode_scope(&scope);
        let decoded = <Argument as BinaryDecodable>::decode(&mut Cursor::new(&wire), &ctx)?;
        let decoded = scope.finish(decoded);
        assert_eq!(decoded.as_ref(), argument);
        drop(decoded);
        assert_eq!(
            context.namespaces().allocation_budget().used_bytes(),
            baseline
        );
        arguments += 1;
        if argument.value_rank > 0 {
            arrays += 1;
            assert_eq!(
                argument.array_dimensions.as_ref().map(Vec::len),
                Some(argument.value_rank as usize)
            );
        }
        Ok(())
    };
    for item in CoreNamespace.load(&mapper)? {
        let item = item?;
        let Some(data) = item.node.as_node().get_attribute(
            TimestampsToReturn::Neither,
            AttributeId::Value,
            &NumericRange::default(),
            &DataEncoding::default(),
        )?
        else {
            continue;
        };
        match &data.value {
            Some(Variant::Array(values)) => {
                if let Values::ExtensionObject(values) = values.values() {
                    for value in values {
                        check(value)?;
                    }
                }
            }
            Some(Variant::ExtensionObject(value)) => check(value)?,
            _ => (),
        }
    }
    assert_eq!(
        arguments, 876,
        "materialized standard Argument corpus changed; review every definition"
    );
    assert_eq!(arrays, 92, "positive-rank standard Argument corpus changed");
    Ok(())
}

#[test]
fn actual_standard_definitions_keep_parent_fields_flags_shape_and_original_owners(
) -> Result<(), Box<dyn Error>> {
    let mut namespaces = NamespaceMap::try_default().expect("test namespace root admission");
    let mapper = NodeSetNamespaceMapper::new(&mut namespaces);
    let budget = mapper.namespaces().allocation_budget().clone();
    let baseline = budget.used_bytes();
    let mut parents = std::collections::BTreeMap::new();
    let mut definitions = std::collections::BTreeMap::new();
    let numeric = |value: &opcua_types::NodeId| -> Result<u32, Box<dyn Error>> {
        if value.namespace != 0 {
            return Err("standard model acquired a foreign namespace".into());
        }
        match value.identifier {
            opcua_types::Identifier::Numeric(value) => Ok(value),
            _ => Err("standard model acquired a non-numeric ID".into()),
        }
    };
    for item in CoreNamespace.load(&mapper)? {
        let item = item?;
        let id = numeric(item.node.as_node().node_id())?;
        for reference in item.references.iter() {
            if reference.type_id.as_ref() == &opcua_types::NodeId::new(0, 45u32) {
                let target = numeric(&reference.target_id)?;
                let (child, parent) = if reference.is_forward {
                    (target, id)
                } else {
                    (id, target)
                };
                if let Some(previous) = parents.insert(child, parent) {
                    assert_eq!(previous, parent);
                }
            }
        }
        if let opcua_nodes::NodeType::DataType(node) = &item.node {
            if let Some(definition) = node.data_type_definition() {
                definitions.insert(id, (node.is_abstract(), definition.clone()));
            }
        }
    }
    assert_eq!(definitions.len(), 227, "standard definition corpus changed");
    let mut structures = 0;
    let mut enums = 0;
    let mut inherited = 0;
    for (id, (is_abstract, definition)) in &definitions {
        match definition {
            opcua_types::DataTypeDefinition::Structure(definition) => {
                structures += 1;
                assert!(definition.allocation_budget().is_same_domain(&budget));
                let parent = parents
                    .get(id)
                    .ok_or("structure direct supertype is absent")?;
                assert_eq!(numeric(&definition.base_data_type)?, *parent);
                if *is_abstract {
                    assert!(definition.default_encoding_id.is_null());
                }
                let fields = definition.fields.as_deref().unwrap_or_default();
                let mut names = std::collections::BTreeSet::new();
                for field in fields {
                    assert!(names.insert(field.name.as_ref()));
                    if field.value_rank > 0 {
                        assert_eq!(
                            field.array_dimensions.as_ref().map(Vec::len),
                            usize::try_from(field.value_rank).ok()
                        );
                    } else {
                        assert_eq!(field.value_rank, -1);
                        assert!(field.array_dimensions.is_none());
                    }
                }
                if let Some((_, opcua_types::DataTypeDefinition::Structure(parent))) =
                    definitions.get(parent)
                {
                    let parent_fields = parent.fields.as_deref().unwrap_or_default();
                    if !parent_fields.is_empty() {
                        assert!(fields.len() >= parent_fields.len());
                        assert_eq!(&fields[..parent_fields.len()], parent_fields);
                        inherited += 1;
                    }
                }
            }
            opcua_types::DataTypeDefinition::Enum(definition) => {
                enums += 1;
                assert!(definition.allocation_budget().is_same_domain(&budget));
            }
        }
    }
    assert_eq!(structures, 169);
    assert_eq!(enums, 58);
    assert_eq!(inherited, 18);
    assert!(
        budget.used_bytes() > baseline,
        "retained definitions lost their original admission"
    );
    drop(definitions);
    assert_eq!(
        budget.used_bytes(),
        baseline,
        "last definition owner did not retire its original backing"
    );
    Ok(())
}
