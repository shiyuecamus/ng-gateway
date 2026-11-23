//! Actual Core namespace, resident lookup, builder, range shape and deletion regressions.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_core_namespace::namespace::CoreNamespace;
use opcua_nodes::address_space::AddressSpace;
use opcua_nodes::import::{ImportedItem, ImportedReference};
use opcua_nodes::variable::VariableSpecification;
use opcua_nodes::{
    AccessLevel, Base, DefaultTypeTree, EventNotifier, MethodBuilder, NodeBase, NodeInsertTarget,
    NodeType, Object, ObjectBuilder, ObjectTypeBuilder, TypeTree, Variable, VariableBuilder,
};
use opcua_types::argument::Argument;
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    array::{values::Values, Array},
    extension_object::ExtensionObject,
    namespaces::NamespaceMap,
    numeric_range::NumericRange,
    BrowseDirection, DataEncoding, DataTypeId, DataValue, EncodingResult, LocalizedText, NodeClass,
    NodeId, ObjectId, ObjectTypeId, QualifiedName, ReferenceTypeId, StatusCode, TimestampsToReturn,
    UAString, Variant,
};

fn fixture_budget() -> ByteBudget {
    {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(128 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    }
}
fn base(
    budget: &ByteBudget,
    id: &NodeId,
    class: NodeClass,
    browse: &str,
    display: &str,
) -> EncodingResult<Base> {
    let name_scope = DecodeScope::new(budget);
    let name = QualifiedName {
        namespace_index: 0,
        name: UAString::copy_from(browse, &name_scope)?,
    };
    let display_scope = DecodeScope::new(budget);
    let display = LocalizedText {
        locale: UAString::null(),
        text: UAString::copy_from(display, &display_scope)?,
    };
    Base::new_full(
        Decoded::cloned(id, DecodeScope::new(budget))?,
        class,
        name_scope.finish(name),
        display_scope.finish(display),
        None,
        None,
        None,
    )
}
fn variable(
    budget: &ByteBudget,
    id: &NodeId,
    name: &str,
    value: Variant,
    declared_type: DataTypeId,
    rank: i32,
    dimensions: Option<&[u32]>,
) -> EncodingResult<Variable> {
    let data_type = NodeId::from(declared_type);
    Variable::new(
        base(budget, id, NodeClass::Variable, name, name)?,
        VariableSpecification {
            data_type: Decoded::cloned(&data_type, DecodeScope::new(budget))?,
            historizing: false,
            value_rank: rank,
            value: Decoded::cloned(&DataValue::value_only(value), DecodeScope::new(budget))?,
            access_level: AccessLevel::CURRENT_READ,
            user_access_level: AccessLevel::CURRENT_READ,
            array_dimensions: dimensions
                .map(|values| {
                    let scope = DecodeScope::new(budget);
                    let mut owned = scope.vector::<u32>(values.len())?;
                    owned.extend_from_slice(values);
                    Ok::<_, opcua_types::Error>(scope.finish(owned))
                })
                .transpose()?,
            minimum_sampling_interval: None,
        },
    )
}
fn insert(space: &mut AddressSpace, item: impl TryInto<ImportedItem, Error = opcua_types::Error>) {
    assert!(space
        .insert(item.try_into().expect("valid admitted node fixture"))
        .expect("resident fixture transaction"));
}
fn make_sample_address_space() -> AddressSpace {
    let budget = fixture_budget();
    let mut space = AddressSpace::new(&budget);
    let mut namespaces = NamespaceMap::new(budget.clone());
    space
        .import_node_set(&CoreNamespace, &mut namespaces)
        .expect("complete Core namespace");
    space
        .register_namespace("urn:test", 1)
        .expect("owned fixture namespace");
    let folder = NodeId::new(1, "SampleFolder");
    let builder = base(&budget, &folder, NodeClass::Object, "Sample", "Sample")
        .and_then(|properties| ObjectBuilder::new(properties, 1))
        .expect("folder properties")
        .organized_by(&NodeId::from(ObjectId::ObjectsFolder))
        .expect("folder reference");
    insert(&mut space, builder);
    for (id, name, value, declared_type) in [
        (
            NodeId::new(1, "v1"),
            "v1",
            Variant::from(30i32),
            DataTypeId::Int32,
        ),
        (
            NodeId::new(1, 300u32),
            "v2",
            Variant::from(true),
            DataTypeId::Boolean,
        ),
        (
            NodeId::new(1, "v3"),
            "v3",
            Variant::from("Hello world"),
            DataTypeId::String,
        ),
        (
            NodeId::new(1, "v4"),
            "v4",
            Variant::from(100.123f64),
            DataTypeId::Double,
        ),
    ] {
        let node = variable(&budget, &id, name, value, declared_type, -1, None)
            .and_then(NodeType::try_from)
            .expect("variable owned properties");
        let refs = DecodeScope::new(&budget).finish(Vec::new());
        assert!(space
            .insert(ImportedItem {
                node,
                references: refs
            })
            .expect("variable transaction"));
        space
            .insert_reference(&folder, &id, &NodeId::from(ReferenceTypeId::HasComponent))
            .expect("component reference");
    }
    space
}
fn object(
    space: &AddressSpace,
    id: &NodeId,
    class: NodeClass,
    browse: &str,
    display: &str,
) -> EncodingResult<ObjectBuilder> {
    base(space.allocation_budget(), id, class, browse, display)
        .and_then(|properties| ObjectBuilder::new(properties, 3))
}

#[test]
fn find_root_folder() {
    let space = make_sample_address_space();
    let node = space
        .find_node(&NodeId::new(0, 84u32))
        .expect("root folder")
        .as_node();
    assert_eq!(node.node_id(), &NodeId::new(0, 84u32));
    assert_eq!(node.node_id(), &ObjectId::RootFolder);
}
#[test]
fn find_objects_folder() {
    assert!(make_sample_address_space()
        .find_node(ObjectId::ObjectsFolder)
        .is_some());
}
#[test]
fn find_types_folder() {
    assert!(make_sample_address_space()
        .find_node(ObjectId::TypesFolder)
        .is_some());
}
#[test]
fn find_views_folder() {
    assert!(make_sample_address_space()
        .find_node(ObjectId::ViewsFolder)
        .is_some());
}
#[test]
fn find_common_nodes() {
    let address_space = make_sample_address_space();
    let nodes: Vec<NodeId> = vec![
        ObjectId::RootFolder.into(),
        ObjectId::ObjectsFolder.into(),
        ObjectId::TypesFolder.into(),
        ObjectId::ViewsFolder.into(),
        ObjectId::DataTypesFolder.into(),
        DataTypeId::BaseDataType.into(),
        // Types
        DataTypeId::Boolean.into(),
        DataTypeId::ByteString.into(),
        DataTypeId::DataValue.into(),
        DataTypeId::DateTime.into(),
        DataTypeId::DiagnosticInfo.into(),
        DataTypeId::Enumeration.into(),
        DataTypeId::ExpandedNodeId.into(),
        DataTypeId::Guid.into(),
        DataTypeId::LocalizedText.into(),
        DataTypeId::NodeId.into(),
        DataTypeId::Number.into(),
        DataTypeId::QualifiedName.into(),
        DataTypeId::StatusCode.into(),
        DataTypeId::String.into(),
        DataTypeId::Structure.into(),
        DataTypeId::XmlElement.into(),
        DataTypeId::Double.into(),
        DataTypeId::Float.into(),
        DataTypeId::Integer.into(),
        DataTypeId::SByte.into(),
        DataTypeId::Int16.into(),
        DataTypeId::Int32.into(),
        DataTypeId::Int64.into(),
        DataTypeId::Byte.into(),
        DataTypeId::UInt16.into(),
        DataTypeId::UInt32.into(),
        DataTypeId::UInt64.into(),
        ObjectId::OpcBinarySchemaTypeSystem.into(),
        ObjectTypeId::DataTypeSystemType.into(),
        // Refs
        ObjectId::ReferenceTypesFolder.into(),
        ReferenceTypeId::References.into(),
        ReferenceTypeId::HierarchicalReferences.into(),
        ReferenceTypeId::HasChild.into(),
        ReferenceTypeId::HasSubtype.into(),
        ReferenceTypeId::Organizes.into(),
        ReferenceTypeId::NonHierarchicalReferences.into(),
        ReferenceTypeId::HasTypeDefinition.into(),
    ];
    for n in nodes {
        assert!(address_space.find_node(&n).is_some());
    }
}
#[test]
fn object_attributes() {
    let budget = fixture_budget();
    let id = NodeId::new(1, "o1");
    let node = Object::new(
        base(&budget, &id, NodeClass::Object, "Browse01", "Display01").expect("object base"),
        EventNotifier::empty(),
    )
    .expect("object properties");
    assert_eq!(node.node_class(), NodeClass::Object);
    assert_eq!(node.node_id(), &id);
    assert_eq!(node.browse_name(), &QualifiedName::new(0, "Browse01"));
    assert_eq!(node.display_name(), &LocalizedText::new("", "Display01"));
}
#[test]
fn find_node_by_id() {
    let space = make_sample_address_space();
    assert!(!space.node_exists(&NodeId::null()));
    assert!(!space.node_exists(&NodeId::new(11, "v3")));
    for id in [
        NodeId::new(1, "v1"),
        NodeId::new(1, 300u32),
        NodeId::new(1, "v3"),
    ] {
        assert!(space.node_exists(&id));
    }
}
#[test]
fn find_references() {
    let space = make_sample_address_space();
    let tree = DefaultTypeTree::new(NamespaceMap::new(space.allocation_budget().clone()));
    let kind = NodeId::from(ReferenceTypeId::Organizes);
    assert_eq!(
        space
            .reference_graph()
            .find_references(
                &NodeId::root_folder_id(),
                Some((&kind, false)),
                &tree,
                BrowseDirection::Forward
            )
            .count(),
        3
    );
    assert_eq!(
        space
            .reference_graph()
            .find_references(
                &NodeId::root_folder_id(),
                None,
                &tree,
                BrowseDirection::Forward
            )
            .count(),
        4
    );
    let refs: Vec<_> = space
        .reference_graph()
        .find_references(
            &NodeId::objects_folder_id(),
            Some((&kind, false)),
            &tree,
            BrowseDirection::Forward,
        )
        .collect();
    assert_eq!(refs.len(), 4);
    assert_eq!(refs[0].reference_type, &kind);
    assert!(space.find_node(refs[0].target_node).is_some());
}
#[test]
fn find_inverse_references() {
    let space = make_sample_address_space();
    let tree = DefaultTypeTree::new(NamespaceMap::new(space.allocation_budget().clone()));
    let kind = NodeId::from(ReferenceTypeId::Organizes);
    assert_eq!(
        space
            .reference_graph()
            .find_references(
                &NodeId::root_folder_id(),
                Some((&kind, false)),
                &tree,
                BrowseDirection::Inverse
            )
            .count(),
        0
    );
    assert_eq!(
        space
            .reference_graph()
            .find_references(
                &NodeId::objects_folder_id(),
                Some((&kind, false)),
                &tree,
                BrowseDirection::Inverse
            )
            .count(),
        1
    );
}
#[test]
fn find_reference_subtypes() {
    let address_space = make_sample_address_space();
    let mut type_tree =
        DefaultTypeTree::new(NamespaceMap::new(address_space.allocation_budget().clone()));
    address_space.load_into_type_tree(&mut type_tree);

    let reference_types = [
        (
            ReferenceTypeId::References,
            ReferenceTypeId::HierarchicalReferences,
        ),
        (ReferenceTypeId::References, ReferenceTypeId::HasChild),
        (ReferenceTypeId::References, ReferenceTypeId::HasSubtype),
        (ReferenceTypeId::References, ReferenceTypeId::Organizes),
        (ReferenceTypeId::References, ReferenceTypeId::Aggregates),
        (ReferenceTypeId::References, ReferenceTypeId::HasProperty),
        (ReferenceTypeId::References, ReferenceTypeId::HasComponent),
        (
            ReferenceTypeId::References,
            ReferenceTypeId::HasOrderedComponent,
        ),
        (ReferenceTypeId::References, ReferenceTypeId::HasEventSource),
        (ReferenceTypeId::References, ReferenceTypeId::HasNotifier),
        (ReferenceTypeId::References, ReferenceTypeId::GeneratesEvent),
        (
            ReferenceTypeId::References,
            ReferenceTypeId::AlwaysGeneratesEvent,
        ),
        (ReferenceTypeId::References, ReferenceTypeId::HasEncoding),
        (
            ReferenceTypeId::References,
            ReferenceTypeId::HasModellingRule,
        ),
        (ReferenceTypeId::References, ReferenceTypeId::HasDescription),
        (
            ReferenceTypeId::References,
            ReferenceTypeId::HasTypeDefinition,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasChild,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasSubtype,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::Organizes,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::Aggregates,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasProperty,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasComponent,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasOrderedComponent,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasEventSource,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasNotifier,
        ),
        (ReferenceTypeId::HasChild, ReferenceTypeId::Aggregates),
        (ReferenceTypeId::HasChild, ReferenceTypeId::HasComponent),
        (
            ReferenceTypeId::HasChild,
            ReferenceTypeId::HasHistoricalConfiguration,
        ),
        (ReferenceTypeId::HasChild, ReferenceTypeId::HasProperty),
        (
            ReferenceTypeId::HasChild,
            ReferenceTypeId::HasOrderedComponent,
        ),
        (ReferenceTypeId::HasChild, ReferenceTypeId::HasSubtype),
        (ReferenceTypeId::Aggregates, ReferenceTypeId::HasComponent),
        (
            ReferenceTypeId::Aggregates,
            ReferenceTypeId::HasHistoricalConfiguration,
        ),
        (ReferenceTypeId::Aggregates, ReferenceTypeId::HasProperty),
        (
            ReferenceTypeId::Aggregates,
            ReferenceTypeId::HasOrderedComponent,
        ),
        (
            ReferenceTypeId::HasComponent,
            ReferenceTypeId::HasOrderedComponent,
        ),
        (
            ReferenceTypeId::HasEventSource,
            ReferenceTypeId::HasNotifier,
        ),
        (
            ReferenceTypeId::HierarchicalReferences,
            ReferenceTypeId::HasNotifier,
        ),
        (
            ReferenceTypeId::References,
            ReferenceTypeId::NonHierarchicalReferences,
        ),
        (
            ReferenceTypeId::NonHierarchicalReferences,
            ReferenceTypeId::GeneratesEvent,
        ),
        (
            ReferenceTypeId::NonHierarchicalReferences,
            ReferenceTypeId::AlwaysGeneratesEvent,
        ),
        (
            ReferenceTypeId::NonHierarchicalReferences,
            ReferenceTypeId::HasEncoding,
        ),
        (
            ReferenceTypeId::NonHierarchicalReferences,
            ReferenceTypeId::HasModellingRule,
        ),
        (
            ReferenceTypeId::NonHierarchicalReferences,
            ReferenceTypeId::HasDescription,
        ),
        (
            ReferenceTypeId::NonHierarchicalReferences,
            ReferenceTypeId::HasTypeDefinition,
        ),
        (
            ReferenceTypeId::GeneratesEvent,
            ReferenceTypeId::AlwaysGeneratesEvent,
        ),
    ];

    // Make sure that subtypes match when subtypes are to be compared and doesn't when they should
    // not be compared.
    reference_types.iter().for_each(|r| {
        let r1 = r.0.into();
        let r2 = r.1.into();
        assert!(type_tree.is_subtype_of(&r2, &r1));
    });
}
#[test]
fn array_as_variable() {
    let budget = fixture_budget();
    let value = Variant::from((0..100i32).collect::<Vec<_>>());
    let node = variable(
        &budget,
        &NodeId::new(2, 1u32),
        "x",
        value,
        DataTypeId::Int32,
        1,
        Some(&[100]),
    )
    .expect("rank1 sample");
    assert_eq!(node.value_rank(), 1);
    assert_eq!(node.array_dimensions(), Some([100u32].as_slice()));
}
#[test]
fn multi_dimension_array_as_variable() {
    let budget = fixture_budget();
    let value = Variant::try_from(((0..100i32).collect::<Vec<_>>(), vec![10u32, 10]))
        .expect("matrix shape");
    let node = variable(
        &budget,
        &NodeId::new(2, 1u32),
        "x",
        value,
        DataTypeId::Int32,
        2,
        Some(&[10, 10]),
    )
    .expect("rank2 sample");
    assert_eq!(node.value_rank(), 2);
    assert_eq!(node.array_dimensions(), Some([10u32, 10].as_slice()));
}
#[test]
fn browse_nodes() {
    let space = make_sample_address_space();
    let tree = DefaultTypeTree::new(NamespaceMap::new(space.allocation_budget().clone()));
    let root = NodeId::from(ObjectId::RootFolder);
    let node = space
        .find_node_by_browse_path(
            &root,
            None,
            &tree,
            BrowseDirection::Forward,
            &["Objects".into(), "Sample".into(), "v1".into()],
        )
        .expect("browse to variable");
    assert_eq!(node.as_node().browse_name(), &QualifiedName::from("v1"));
    assert!(space
        .find_node_by_browse_path(
            &root,
            None,
            &tree,
            BrowseDirection::Forward,
            &["Objects".into(), "Sample".into(), "vxxx".into()]
        )
        .is_none());
}
#[test]
fn object_builder() {
    let mut space = make_sample_address_space();
    let budget = space.allocation_budget().clone();
    let ty = NodeId::new(1, "HelloType");
    let builder = base(
        &budget,
        &ty,
        NodeClass::ObjectType,
        "HelloType",
        "HelloType",
    )
    .and_then(|properties| ObjectTypeBuilder::new(properties, 1))
    .expect("type properties")
    .subtype_of(&NodeId::from(ObjectTypeId::BaseObjectType))
    .expect("subtype reference");
    insert(&mut space, builder);
    let id = NodeId::new(1, "Hello");
    let builder = object(&space, &id, NodeClass::Object, "Foo", "Foo")
        .expect("object properties")
        .event_notifier(EventNotifier::SUBSCRIBE_TO_EVENTS)
        .organized_by(&NodeId::from(ObjectId::ObjectsFolder))
        .expect("parent reference")
        .has_type_definition(&ty)
        .expect("type reference");
    insert(&mut space, builder);
    assert!(matches!(space.find_node(&id), Some(NodeType::Object(_))));
    assert!(space.reference_graph().has_reference(
        &NodeId::from(ObjectId::ObjectsFolder),
        &id,
        ReferenceTypeId::Organizes
    ));
    assert!(space
        .reference_graph()
        .has_reference(&id, &ty, ReferenceTypeId::HasTypeDefinition));
}
#[test]
fn object_type_builder() {
    let mut space = make_sample_address_space();
    let budget = space.allocation_budget().clone();
    let id = NodeId::new(1, "HelloType");
    let builder = base(
        &budget,
        &id,
        NodeClass::ObjectType,
        "HelloType",
        "HelloType",
    )
    .and_then(|properties| ObjectTypeBuilder::new(properties, 1))
    .expect("type properties")
    .subtype_of(&NodeId::from(ObjectTypeId::BaseObjectType))
    .expect("subtype reference");
    insert(&mut space, builder);
    assert!(matches!(
        space.find_node(&id),
        Some(NodeType::ObjectType(_))
    ));
    assert!(space.reference_graph().has_reference(
        &NodeId::from(ObjectTypeId::BaseObjectType),
        &id,
        ReferenceTypeId::HasSubtype
    ));
}
#[test]
fn variable_builder() {
    let budget = fixture_budget();
    assert!(
        matches!(base(&budget,&NodeId::null(),NodeClass::Variable,"","").and_then(|properties| VariableBuilder::new(properties, 0)),Err(error) if error.status()==StatusCode::BadNodeAttributesInvalid)
    );
    let id = NodeId::new(1, "Hello");
    let builder = base(
        &budget,
        &id,
        NodeClass::Variable,
        "BrowseName",
        "DisplayName",
    )
    .and_then(|properties| VariableBuilder::new(properties, 0))
    .expect("variable properties")
    .description(
        Decoded::cloned(&LocalizedText::from("Desc"), DecodeScope::new(&budget))
            .expect("description admission"),
    )
    .expect("description")
    .data_type(DecodeScope::new(&budget).finish(NodeId::from(DataTypeId::UInt32)))
    .expect("data type")
    .historizing(true)
    .value(DecodeScope::new(&budget).finish(Variant::from(999u32)))
    .expect("scalar value")
    .minimum_sampling_interval(Some(123.0))
    .expect("sampling interval");
    let item = ImportedItem::try_from(builder).expect("complete variable");
    let NodeType::Variable(node) = item.node else {
        panic!("wrong node class")
    };
    assert_eq!(node.node_id(), &id);
    assert_eq!(node.browse_name(), &QualifiedName::new(0, "BrowseName"));
    assert_eq!(node.display_name(), &LocalizedText::from("DisplayName"));
    assert_eq!(node.data_type(), &DataTypeId::UInt32);
    assert_eq!(node.description(), Some(&LocalizedText::from("Desc")));
    assert_eq!(node.value_rank(), -1);
    assert!(node.array_dimensions().is_none());
    assert!(node.historizing());
    assert_eq!(
        node.value(
            TimestampsToReturn::Neither,
            &NumericRange::default(),
            &DataEncoding::Binary,
            0.0
        )
        .expect("owned read")
        .value
        .as_ref(),
        Some(&Variant::from(999u32))
    );
    assert_eq!(node.minimum_sampling_interval(), Some(123.0));
    // The old rank10/three-dimension/scalar fixture was invalid; the new owner rejects it.
    let builder = base(
        &budget,
        &NodeId::new(1, "BadShape"),
        NodeClass::Variable,
        "BadShape",
        "BadShape",
    )
    .and_then(|properties| VariableBuilder::new(properties, 0))
    .expect("staged variable")
    .data_type(DecodeScope::new(&budget).finish(NodeId::from(DataTypeId::UInt32)))
    .expect("type")
    .value_rank(10)
    .expect("empty rank declaration");
    assert!(builder
        .array_dimensions(Some(
            Decoded::cloned(&vec![1u32, 2, 3], DecodeScope::new(&budget))
                .expect("dimensions admission")
        ))
        .is_err());
    let mut space = make_sample_address_space();
    let budget = space.allocation_budget().clone();
    let builder = base(
        &budget,
        &id,
        NodeClass::Variable,
        "BrowseName",
        "DisplayName",
    )
    .and_then(|properties| VariableBuilder::new(properties, 1))
    .expect("variable properties")
    .data_type(DecodeScope::new(&budget).finish(NodeId::from(DataTypeId::UInt32)))
    .expect("type")
    .value(DecodeScope::new(&budget).finish(Variant::from(999u32)))
    .expect("value")
    .organized_by(&NodeId::from(ObjectId::ObjectsFolder))
    .expect("parent reference");
    insert(&mut space, builder);
    assert!(space.find_node(&id).is_some());
    assert!(space.reference_graph().has_reference(
        &NodeId::from(ObjectId::ObjectsFolder),
        &id,
        ReferenceTypeId::Organizes
    ));
}
#[test]
fn method_builder() {
    let mut space = make_sample_address_space();
    let budget = space.allocation_budget().clone();
    let id = NodeId::new(1, "HelloWorld");
    let out = NodeId::new(1, "HelloWorldOut");
    let method = base(&budget, &id, NodeClass::Method, "HelloWorld", "HelloWorld")
        .and_then(|properties| MethodBuilder::new(properties, 1))
        .expect("method properties")
        .component_of(&NodeId::from(ObjectId::ObjectsFolder))
        .expect("method parent");
    let method = ImportedItem::try_from(method).expect("method item");
    let argument = ExtensionObject::build(DecodeScope::new(&budget), |scope| {
        Ok(Argument {
            name: UAString::copy_from("Result", scope)?,
            data_type: NodeId::from(DataTypeId::String),
            value_rank: -1,
            array_dimensions: None,
            description: LocalizedText::null(),
        })
    })
    .expect("Argument body");
    let value = Variant::Array(Box::new(Array::from(Values::ExtensionObject(vec![
        argument,
    ]))));
    let node = variable(
        &budget,
        &out,
        "OutputArguments",
        value,
        DataTypeId::Argument,
        1,
        Some(&[1]),
    )
    .and_then(NodeType::try_from)
    .expect("argument property");
    let ref_scope = DecodeScope::new(&budget);
    let mut refs = StagedVec::new(&ref_scope, 1).expect("reference metadata");
    refs.push_with(|| {
        Ok(ImportedReference {
            target_id: Decoded::cloned(&id, DecodeScope::new(&budget))?,
            type_id: DecodeScope::new(&budget).finish(NodeId::from(ReferenceTypeId::HasProperty)),
            is_forward: false,
        })
    })
    .expect("property reference");
    let scope = DecodeScope::new(&budget);
    let mut items = StagedVec::new(&scope, 2).expect("method transaction metadata");
    items.push_with(|| Ok(method)).expect("method row");
    items
        .push_with(|| {
            Ok(ImportedItem {
                node,
                references: refs.finish()?,
            })
        })
        .expect("property row");
    assert_eq!(
        space
            .insert_batch(items, space.namespaces().clone())
            .expect("complete method transaction"),
        2
    );
    assert!(matches!(space.find_node(&id), Some(NodeType::Method(_))));
    let tree = DefaultTypeTree::new(NamespaceMap::new(budget.clone()));
    let kind = NodeId::from(ReferenceTypeId::HasProperty);
    let refs: Vec<_> = space
        .reference_graph()
        .find_references(&id, Some((&kind, false)), &tree, BrowseDirection::Forward)
        .collect();
    assert_eq!(refs.len(), 1);
    let NodeType::Variable(node) = space.find_node(refs[0].target_node).expect("property node")
    else {
        panic!("wrong property class")
    };
    assert_eq!(node.data_type(), &DataTypeId::Argument);
    assert_eq!(node.display_name(), &LocalizedText::from("OutputArguments"));
    let value = node
        .value(
            TimestampsToReturn::Neither,
            &NumericRange::default(),
            &DataEncoding::Binary,
            0.0,
        )
        .expect("owned arguments");
    let Some(Variant::Array(array)) = value.value.as_ref() else {
        panic!("Argument array expected")
    };
    let Values::ExtensionObject(values) = array.values() else {
        panic!("EO array expected")
    };
    assert_eq!(values.len(), 1);
    let argument = values[0].inner_as::<Argument>().expect("typed Argument");
    assert_eq!(argument.name, UAString::from("Result"));
    assert_eq!(argument.data_type, DataTypeId::String);
    assert_eq!(argument.value_rank, -1);
    assert!(argument.array_dimensions.is_none());
    assert_eq!(argument.description, LocalizedText::null());
}
#[test]
fn simple_delete_node() {
    let mut space = make_sample_address_space();
    let id = NodeId::new(1, "Hello");
    let root = NodeId::root_folder_id();
    let builder = object(&space, &id, NodeClass::Object, "Foo", "Foo")
        .expect("properties")
        .organized_by(&root)
        .expect("parent reference");
    insert(&mut space, builder);
    assert!(space.find_node(&id).is_some());
    assert!(space
        .reference_graph()
        .has_reference(&root, &id, ReferenceTypeId::Organizes));
    space.delete(&id, true);
    assert!(space.find_node(&id).is_none());
    assert!(space.find_node(&root).is_some());
    assert!(!space
        .reference_graph()
        .has_reference(&root, &id, ReferenceTypeId::Organizes));
}
#[test]
fn delete_node() {
    for delete_target in [false, true] {
        let mut space = make_sample_address_space();
        let budget = space.allocation_budget().clone();
        let ty = NodeId::new(1, "HelloType");
        let id = NodeId::new(1, "Hello");
        let parent = NodeId::from(ObjectId::ObjectsFolder);
        let builder = base(
            &budget,
            &ty,
            NodeClass::ObjectType,
            "HelloType",
            "HelloType",
        )
        .and_then(|properties| ObjectTypeBuilder::new(properties, 1))
        .expect("type properties")
        .subtype_of(&NodeId::from(ObjectTypeId::BaseObjectType))
        .expect("type parent");
        insert(&mut space, builder);
        let builder = object(&space, &id, NodeClass::Object, "Foo", "Foo")
            .expect("properties")
            .event_notifier(EventNotifier::SUBSCRIBE_TO_EVENTS)
            .organized_by(&parent)
            .expect("parent")
            .has_type_definition(&ty)
            .expect("type");
        insert(&mut space, builder);
        assert!(space.find_node(&id).is_some());
        assert!(space
            .reference_graph()
            .has_reference(&parent, &id, ReferenceTypeId::Organizes));
        assert!(!space
            .reference_graph()
            .has_reference(&id, &parent, ReferenceTypeId::Organizes));
        assert!(space.reference_graph().has_reference(
            &id,
            &ty,
            ReferenceTypeId::HasTypeDefinition
        ));
        space.delete(&id, delete_target);
        assert!(space.find_node(&id).is_none());
        assert_eq!(
            space
                .reference_graph()
                .has_reference(&parent, &id, ReferenceTypeId::Organizes),
            !delete_target
        );
        assert!(!space.reference_graph().has_reference(
            &id,
            &ty,
            ReferenceTypeId::HasTypeDefinition
        ));
    }
}
