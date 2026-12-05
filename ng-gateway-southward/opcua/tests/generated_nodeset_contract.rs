//! The exact current producer output implements the actual native import contract without facades.
#[path = "fixtures/generated_nodeset/mod.rs"]
mod generated;
use generated::GeneratedContract;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_nodes::import::{ImportedItem, NodeSetImport};
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope},
    namespaces::{mapper::NodeSetNamespaceMapper, NamespaceMap},
    numeric_range::NumericRange,
    AttributeId, DataEncoding, Error as OpcuaTypesError, NodeClass, NodeId, QualifiedName,
    StatusCode, TimestampsToReturn, Variant,
};
use std::error::Error;

#[test]
fn current_generated_all_node_classes_use_original_namespace_bindings() -> Result<(), Box<dyn Error>>
{
    let root73 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root73.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut namespaces = NamespaceMap::new(budget.clone());
    assert_eq!(namespaces.add_namespace("urn:pre-existing")?, 1);
    let mut mapper = NodeSetNamespaceMapper::new(&mut namespaces);
    let model = GeneratedContract;
    model.register_namespaces(&mut mapper)?;
    let scope = DecodeScope::new(&budget);
    let mut nodes = StagedVec::<ImportedItem>::new(&scope, 8)?;
    let mut loaded = model.load(&mapper)?;
    for _ in 0..8 {
        nodes.push_with(|| {
            loaded.next().ok_or_else(|| {
                OpcuaTypesError::new(
                    StatusCode::BadInternalError,
                    "Generated NodeSet ended before all eight classes",
                )
            })?
        })?;
    }
    assert!(loaded.next().is_none());
    assert_eq!(nodes.as_slice().len(), 8);
    for class in [
        NodeClass::Object,
        NodeClass::ObjectType,
        NodeClass::ReferenceType,
        NodeClass::DataType,
        NodeClass::Method,
        NodeClass::View,
        NodeClass::VariableType,
        NodeClass::Variable,
    ] {
        assert_eq!(
            nodes
                .as_slice()
                .iter()
                .filter(|n| n.node.as_node().node_class() == class)
                .count(),
            1
        );
    }
    for node in nodes.as_slice() {
        assert_eq!(node.node.as_node().node_id().namespace, 2);
    }
    let sample = nodes
        .as_slice()
        .iter()
        .find(|n| n.node.as_node().node_id() == &NodeId::new(2, "sample"))
        .ok_or("missing generated string identity")?;
    assert_eq!(
        sample.node.as_node().browse_name(),
        &QualifiedName::new(2, "plain:child")
    );
    let value = sample
        .node
        .as_node()
        .get_attribute(
            TimestampsToReturn::Neither,
            AttributeId::Value,
            &NumericRange::default(),
            &DataEncoding::default(),
        )?
        .ok_or("missing generated Value")?;
    assert_eq!(value.value, Some(Variant::UInt32(7)));
    Ok(())
}

#[test]
fn current_generated_missing_binding_is_an_error_before_a_node_is_emitted(
) -> Result<(), Box<dyn Error>> {
    let root74 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root74.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut namespaces = NamespaceMap::new(budget.clone());
    let mapper = NodeSetNamespaceMapper::new(&mut namespaces);
    let model = GeneratedContract;
    let mut loaded = model.load(&mapper)?;
    let first = loaded.next().ok_or("empty generated model")?;
    assert!(matches!(first,Err(error)if error.status()==StatusCode::BadNodeIdUnknown));
    Ok(())
}

#[test]
fn current_generated_registration_quota_refusal_keeps_original_table() -> Result<(), Box<dyn Error>>
{
    let root75 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root75.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let mut namespaces = NamespaceMap::new(budget.clone());
    {
        let mut mapper = NodeSetNamespaceMapper::new(&mut namespaces);
        assert!(
            matches!(GeneratedContract.register_namespaces(&mut mapper),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
    }
    assert_eq!(namespaces.len(), 1);
    assert!(namespaces
        .get_index("urn:ng-gateway:generated-nodeset")
        .is_none());
    assert_eq!(budget.used_bytes(), root75);
    Ok(())
}
