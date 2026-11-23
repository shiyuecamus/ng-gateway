//! Actual MMS types establish representations without synthesizing SCL nameplates.
use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as DecodeLimits},
    engineering::{
        observation::{Error, Fcd, Input, Limits, ObservedDataSet, ObservedReport},
        selection::{Error as SelectionError, FieldPath, ReadBinding, Step},
        DataSetMember, FunctionalConstraint, MmsScalar, Model, NodeKind, PathComponent,
        ReportEvidence, ValueType,
    },
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{
            self, ObjectName, Pdu, Response, TypeComponent, TypeSpecification, VariableDefinition,
        },
        data::AccessResult,
        report::rcb::{Kind, Layout},
    },
};
use std::{borrow::Cow, error::Error as StdError};

/// Anonymous dimensions must stay compact rather than rejecting or expanding their product.
#[test]
fn nested_unnamed_arrays_enter_the_common_graph_without_element_expansion(
) -> Result<(), Box<dyn StdError>> {
    let root = TypeSpecification::Array {
        packed: true,
        elements: 65536,
        element: Box::new(TypeSpecification::Array {
            packed: false,
            elements: 65536,
            element: Box::new(status()),
        }),
    };
    let fcds = [fcd(&root)];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            domains: &["PlantDomain"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        Limits {
            max_nodes: 64,
            max_array_elements: 65536,
            ..Limits::default()
        },
    )?;
    let object = model.servers()[0].logical_devices[0].logical_nodes[0]
        .object("Ind")
        .ok_or("nested root missing")?;
    assert_eq!(object.children.len(), 3);
    assert_eq!(
        object
            .array_dimensions
            .iter()
            .map(|axis| (axis.count, axis.packed))
            .collect::<Vec<_>>(),
        [(Some(65536), Some(true)), (Some(65536), Some(false))]
    );
    Ok(())
}

/// Every dimension must be selected before scalar projection or structural descent.
#[test]
fn nested_array_indices_preserve_zero_order_bounds_and_companion_identity(
) -> Result<(), Box<dyn StdError>> {
    let root = TypeSpecification::Array {
        packed: false,
        elements: 2,
        element: Box::new(TypeSpecification::Array {
            packed: true,
            elements: 3,
            element: Box::new(status()),
        }),
    };
    let fcds = [fcd(&root)];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            domains: &["PlantDomain"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        Limits::default(),
    )?;
    let server = &model.servers()[0];
    let mut value = path("stVal");
    let mut quality = path("q");
    let mut time = path("t");
    for path in [&mut value, &mut quality, &mut time] {
        path[0].indices = vec![0, 2];
    }
    let binding = ReadBinding::new(
        server,
        field(&value),
        Some(field(&quality)),
        Some(field(&time)),
    )?;
    assert_eq!(
        binding.value.steps().collect::<Vec<_>>(),
        [Step::Index(0), Step::Index(2), Step::Component("stVal")]
    );
    let member = DataSetMember {
        variable: VariableDefinition {
            name: ObjectName::Domain {
                domain: "PlantDomain".into(),
                item: "GGIO1$ST$Ind".into(),
            },
            alternate_access: Some(AlternateAccess {
                entries: vec![Entry {
                    component_name: None,
                    selection: Selection::Index(0),
                    nested: Some(AlternateAccess {
                        entries: vec![Entry {
                            component_name: None,
                            selection: Selection::Index(2),
                            nested: Some(AlternateAccess {
                                entries: vec![Entry {
                                    component_name: None,
                                    selection: Selection::Component("stVal".into()),
                                    nested: None,
                                }],
                            }),
                        }],
                    }),
                }],
            }),
        },
    };
    assert!(member.binding()?.contains(&binding.value)?);
    let flattened = DataSetMember {
        variable: VariableDefinition {
            name: ObjectName::Domain {
                domain: "PlantDomain".into(),
                item: "GGIO1$ST$Ind$stVal".into(),
            },
            alternate_access: None,
        },
    };
    assert!(!flattened.binding()?.contains(&binding.value)?);
    let aggregate = DataSetMember {
        variable: VariableDefinition {
            name: member.variable.name.clone(),
            alternate_access: None,
        },
    };
    assert!(aggregate.binding()?.contains(&binding.value)?);
    let missing_inner = DataSetMember {
        variable: VariableDefinition {
            name: member.variable.name.clone(),
            alternate_access: Some(AlternateAccess {
                entries: vec![Entry {
                    component_name: None,
                    selection: Selection::Index(0),
                    nested: Some(AlternateAccess {
                        entries: vec![Entry {
                            component_name: None,
                            selection: Selection::Component("stVal".into()),
                            nested: None,
                        }],
                    }),
                }],
            }),
        },
    };
    assert!(!missing_inner.binding()?.contains(&binding.value)?);
    quality[0].indices = vec![0, 1];
    assert!(matches!(
        ReadBinding::new(server, field(&value), Some(field(&quality)), None),
        Err(SelectionError::FieldRelationship)
    ));
    for indices in [vec![], vec![0]] {
        value[0].indices = indices;
        assert!(matches!(
            server.resolve(field(&value)),
            Err(SelectionError::WholeArray)
        ));
    }
    for indices in [vec![2, 0], vec![0, 3], vec![0, 0, 0]] {
        value[0].indices = indices;
        assert!(matches!(
            server.resolve(field(&value)),
            Err(SelectionError::Index)
        ));
    }
    value[0].indices = vec![0, 0];
    value[1].indices = vec![0];
    assert!(matches!(
        server.resolve(field(&value)),
        Err(SelectionError::Index)
    ));
    let whole = [PathComponent {
        name: "Ind".into(),
        indices: vec![0],
    }];
    assert!(matches!(
        server.resolve(field(&whole))?.value_constraint(),
        Err(SelectionError::WholeArray)
    ));
    Ok(())
}

/// FC projections keep every axis's packing even when their union is unknown.
#[test]
fn nested_array_fc_projections_retain_independent_packing_and_reject_dimension_conflicts(
) -> Result<(), Box<dyn StdError>> {
    let primitive = || TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("value".into()),
            specification: TypeSpecification::Boolean,
        }],
    };
    let left = TypeSpecification::Array {
        packed: true,
        elements: 2,
        element: Box::new(TypeSpecification::Array {
            packed: false,
            elements: 3,
            element: Box::new(primitive()),
        }),
    };
    let right = TypeSpecification::Array {
        packed: false,
        elements: 2,
        element: Box::new(TypeSpecification::Array {
            packed: true,
            elements: 3,
            element: Box::new(primitive()),
        }),
    };
    let fcds = [
        fcd(&left),
        Fcd {
            read: None,
            functional_constraint: FunctionalConstraint::Mx,
            ..fcd(&right)
        },
    ];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            domains: &["PlantDomain"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        Limits::default(),
    )?;
    let object = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0];
    assert_eq!(
        object
            .array_dimensions
            .iter()
            .map(|axis| axis.packed)
            .collect::<Vec<_>>(),
        [None, None]
    );
    assert_eq!(
        object.projections[0]
            .array_dimensions
            .iter()
            .map(|axis| axis.packed)
            .collect::<Vec<_>>(),
        [Some(true), Some(false)]
    );
    assert_eq!(
        object.projections[1]
            .array_dimensions
            .iter()
            .map(|axis| axis.packed)
            .collect::<Vec<_>>(),
        [Some(false), Some(true)]
    );
    let wrong = TypeSpecification::Array {
        packed: false,
        elements: 2,
        element: Box::new(TypeSpecification::Array {
            packed: true,
            elements: 4,
            element: Box::new(primitive()),
        }),
    };
    let fcds = [
        fcd(&left),
        Fcd {
            read: None,
            functional_constraint: FunctionalConstraint::Mx,
            ..fcd(&wrong)
        },
    ];
    assert!(matches!(
        Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                domains: &["PlantDomain"],
                fcds: &fcds,
                data_sets: &[],
                reports: &[]
            },
            Limits::default()
        ),
        Err(Error::Conflict(_))
    ));
    Ok(())
}

#[test]
fn actual_named_fcd_and_field_types_enter_the_common_graph_without_nameplate_inference(
) -> Result<(), Box<dyn StdError>> {
    let names = [
        ObjectName::Vmd(Cow::Borrowed("ActualStatus")),
        ObjectName::Association(Cow::Borrowed("ActualBoolean")),
    ];
    let body = TypeSpecification::Structure {
        packed: false,
        components: vec![
            TypeComponent {
                name: Some(Cow::Borrowed("stVal")),
                specification: TypeSpecification::Named(names[1].clone()),
            },
            TypeComponent {
                name: Some(Cow::Borrowed("q")),
                specification: TypeSpecification::BitString(-13),
            },
            TypeComponent {
                name: Some(Cow::Borrowed("t")),
                specification: TypeSpecification::UtcTime,
            },
        ],
    };
    let boolean = TypeSpecification::Boolean;
    let definitions = [
        ng_proto_iec61850::mms::named::Definition {
            name: &names[0],
            specification: &body,
        },
        ng_proto_iec61850::mms::named::Definition {
            name: &names[1],
            specification: &boolean,
        },
    ];
    let root = TypeSpecification::Named(names[0].clone());
    let fcds = [fcd(&root)];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &definitions,
            domains: &["PlantDomain"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        Limits::default(),
    )?;
    let server = &model.servers()[0];
    assert!(server.ied_name.is_none());
    let value = path("stVal");
    let quality = path("q");
    let time = path("t");
    let binding = ReadBinding::new(
        server,
        field(&value),
        Some(field(&quality)),
        Some(field(&time)),
    )?;
    assert!(matches!(
        binding.value.node.kind,
        NodeKind::Value(ValueType::Observed(MmsScalar::Boolean))
    ));
    assert!(Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &definitions[..1],
            domains: &["PlantDomain"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[]
        },
        Limits::default()
    )
    .is_err());
    Ok(())
}
fn status() -> TypeSpecification<'static> {
    TypeSpecification::Structure {
        packed: false,
        components: vec![
            TypeComponent {
                name: Some(Cow::Borrowed("stVal")),
                specification: TypeSpecification::Boolean,
            },
            TypeComponent {
                name: Some(Cow::Borrowed("q")),
                specification: TypeSpecification::BitString(-13),
            },
            TypeComponent {
                name: Some(Cow::Borrowed("t")),
                specification: TypeSpecification::UtcTime,
            },
        ],
    }
}
fn fcd<'a>(specification: &'a TypeSpecification<'static>) -> Fcd<'a, 'static> {
    Fcd {
        read: None,
        domain: "PlantDomain",
        logical_node: "GGIO1",
        object: "Ind",
        functional_constraint: FunctionalConstraint::St,
        specification,
    }
}
fn field<'a>(path: &'a [PathComponent]) -> FieldPath<'a> {
    FieldPath {
        domain: "PlantDomain",
        logical_node: "GGIO1",
        functional_constraint: None,
        path,
    }
}
fn path(name: &str) -> Vec<PathComponent> {
    vec![
        PathComponent {
            name: "Ind".into(),
            indices: Vec::new(),
        },
        PathComponent {
            name: name.into(),
            indices: Vec::new(),
        },
    ]
}

#[test]
fn observed_values_use_the_same_selection_and_explicit_semantic_relationships(
) -> Result<(), Box<dyn StdError>> {
    let specification = status();
    let roots = [fcd(&specification)];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            reports: &[],
            data_sets: &[],
            domains: &["PlantDomain"],
            fcds: &roots,
        },
        Limits::default(),
    )?;
    let server = &model.servers()[0];
    assert_eq!(server.ied_name, None);
    assert!(server.access_points.is_empty());
    let device = server.device("PlantDomain").ok_or("missing domain")?;
    assert_eq!(device.declared_instance, None);
    let node = device.node("GGIO1").ok_or("missing LN")?;
    assert_eq!(node.declared_class, None);
    let object = node.object("Ind").ok_or("missing FCD")?;
    assert!(matches!(
        object.kind,
        NodeKind::DataObject {
            cdc: None,
            transient: None
        }
    ));
    assert_eq!(object.value_kind, None);
    assert!(object.change_triggers.is_none());
    assert!(object.default_values.is_empty());
    assert_eq!(object.structure_packed, Some(false));
    let value = path("stVal");
    let quality = path("q");
    let time = path("t");
    let binding = ReadBinding::new(
        server,
        field(&value),
        Some(field(&quality)),
        Some(field(&time)),
    )?;
    assert!(matches!(
        binding.quality.ok_or("quality")?.node.kind,
        NodeKind::Value(ValueType::Observed(MmsScalar::BitString(-13)))
    ));
    assert!(server.device("LD0").is_none());
    Ok(())
}
#[test]
fn array_and_structure_packing_are_independent_and_arrays_stay_compact(
) -> Result<(), Box<dyn StdError>> {
    let specification = TypeSpecification::Array {
        packed: true,
        elements: 3,
        element: Box::new(status()),
    };
    let roots = [fcd(&specification)];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            reports: &[],
            data_sets: &[],
            domains: &["PlantDomain"],
            fcds: &roots,
        },
        Limits::default(),
    )?;
    let object = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0];
    assert_eq!(object.array_dimensions[0].count, Some(3));
    assert_eq!(object.array_dimensions[0].packed, Some(true));
    assert_eq!(object.structure_packed, Some(false));
    assert_eq!(object.children.len(), 3);
    let limits = Limits {
        max_array_elements: 2,
        ..Limits::default()
    };
    assert!(matches!(
        Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                reports: &[],
                data_sets: &[],
                domains: &["PlantDomain"],
                fcds: &roots
            },
            limits
        ),
        Err(Error::Limit("array cardinality"))
    ));
    Ok(())
}
#[test]
fn unknown_names_duplicates_and_budget_exhaustion_do_not_return_partial_graphs(
) -> Result<(), Box<dyn StdError>> {
    let specification = status();
    let roots = [fcd(&specification)];
    assert!(matches!(
        Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                reports: &[],
                data_sets: &[],
                domains: &[],
                fcds: &roots
            },
            Limits::default()
        ),
        Err(Error::Invalid("observed owner domain not enumerated"))
    ));
    let duplicate = [fcd(&specification), fcd(&specification)];
    assert!(matches!(
        Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                reports: &[],
                data_sets: &[],
                domains: &["PlantDomain"],
                fcds: &duplicate
            },
            Limits::default()
        ),
        Err(Error::Invalid("duplicate FCD type"))
    ));
    for limits in [
        Limits {
            max_nodes: 1,
            ..Limits::default()
        },
        Limits {
            max_bytes: 1,
            ..Limits::default()
        },
        Limits {
            max_depth: 1,
            ..Limits::default()
        },
    ] {
        assert!(matches!(
            Model::from_observations(
                Input {
                    variable_directories: &[],
                    named_types: &[],
                    reports: &[],
                    data_sets: &[],
                    domains: &["PlantDomain"],
                    fcds: &roots
                },
                limits
            ),
            Err(Error::Limit(_))
        ));
    }
    let unnamed = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: None,
            specification: TypeSpecification::Boolean,
        }],
    };
    let roots = [fcd(&unnamed)];
    assert!(matches!(
        Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                reports: &[],
                data_sets: &[],
                domains: &["PlantDomain"],
                fcds: &roots
            },
            Limits::default()
        ),
        Err(Error::Unsupported("unnamed structure component"))
    ));
    Ok(())
}

#[test]
fn multiple_fc_projections_merge_semantic_names_without_changing_wire_order(
) -> Result<(), Box<dyn StdError>> {
    let st = status();
    let cf = TypeSpecification::Structure {
        packed: true,
        components: vec![
            TypeComponent {
                name: Some(Cow::Borrowed("description")),
                specification: TypeSpecification::VisibleString(-255),
            },
            TypeComponent {
                name: Some(Cow::Borrowed("stVal")),
                specification: TypeSpecification::Boolean,
            },
        ],
    };
    let mut configuration = fcd(&cf);
    configuration.functional_constraint = FunctionalConstraint::Cf;
    // Deliberately reverse enumeration order; identity grouping must still be deterministic.
    let roots = [configuration, fcd(&st)];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            reports: &[],
            data_sets: &[],
            domains: &["PlantDomain"],
            fcds: &roots,
        },
        Limits::default(),
    )?;
    let server = &model.servers()[0];
    let object = server
        .device("PlantDomain")
        .and_then(|device| device.node("GGIO1"))
        .and_then(|node| node.object("Ind"))
        .ok_or("missing DO")?;
    assert_eq!(object.children.len(), 4);
    assert_eq!(object.structure_packed, None);
    assert_eq!(object.projections.len(), 2);
    for (fc, expected, packed) in [
        (FunctionalConstraint::St, vec!["stVal", "q", "t"], false),
        (FunctionalConstraint::Cf, vec!["description", "stVal"], true),
    ] {
        let projection = object
            .projections
            .iter()
            .find(|projection| projection.functional_constraint == fc)
            .ok_or("projection")?;
        assert_eq!(projection.structure_packed, Some(packed));
        assert_eq!(
            projection
                .child_order
                .iter()
                .map(|index| object.children[*index].name.as_ref())
                .collect::<Vec<_>>(),
            expected
        );
    }
    let value = path("stVal");
    assert!(matches!(
        ReadBinding::new(server, field(&value), None, None),
        Err(ng_proto_iec61850::engineering::selection::Error::AmbiguousConstraint)
    ));
    let mut selected = field(&value);
    selected.functional_constraint = Some(FunctionalConstraint::St);
    let quality = path("q");
    let binding = ReadBinding::new(server, selected, Some(field(&quality)), None)?;
    assert_eq!(binding.value.value_constraint()?, FunctionalConstraint::St);
    let mut selected = field(&quality);
    selected.functional_constraint = Some(FunctionalConstraint::Cf);
    assert!(matches!(
        server.resolve(selected),
        Err(ng_proto_iec61850::engineering::selection::Error::Missing)
    ));
    Ok(())
}

#[test]
fn contradictory_projection_types_and_shapes_fail_closed() {
    let st = status();
    for cf in [
        TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some(Cow::Borrowed("stVal")),
                specification: TypeSpecification::Integer(32),
            }],
        },
        TypeSpecification::Array {
            packed: false,
            elements: 2,
            element: Box::new(status()),
        },
    ] {
        let mut configuration = fcd(&cf);
        configuration.functional_constraint = FunctionalConstraint::Cf;
        let roots = [fcd(&st), configuration];
        assert!(matches!(
            Model::from_observations(
                Input {
                    variable_directories: &[],
                    named_types: &[],
                    reports: &[],
                    data_sets: &[],
                    domains: &["PlantDomain"],
                    fcds: &roots
                },
                Limits::default()
            ),
            Err(Error::Conflict(_))
        ));
    }
}

#[test]
fn observed_dataset_preserves_wire_order_duplicates_scope_range_and_unknown_declarations(
) -> Result<(), Box<dyn StdError>> {
    let repeated = VariableDefinition {
        name: ObjectName::Domain {
            domain: Cow::Borrowed("PlantDomain"),
            item: Cow::Borrowed("GGIO1$ST$Ind$stVal"),
        },
        alternate_access: None,
    };
    let members = [
        repeated.clone(),
        repeated,
        VariableDefinition {
            name: ObjectName::Association(Cow::Borrowed("nativeValue")),
            alternate_access: Some(AlternateAccess {
                entries: vec![Entry {
                    component_name: Some(Cow::Borrowed("window")),
                    selection: Selection::IndexRange {
                        low_index: 0,
                        count: 3,
                    },
                    nested: None,
                }],
            }),
        },
    ];
    let sets = [ObservedDataSet {
        domain: "PlantDomain",
        logical_node: "LLN0",
        name: "Events",
        deletable: true,
        members: &members,
    }];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            reports: &[],
            domains: &["PlantDomain"],
            fcds: &[],
            data_sets: &sets,
        },
        Limits::default(),
    )?;
    let server = &model.servers()[0];
    let device = server.device("PlantDomain").ok_or("missing domain")?;
    assert!(device.declared_instance.is_none());
    let node = device.node("LLN0").ok_or("missing native dataset owner")?;
    assert!(node.declared_class.is_none());
    assert!(node.objects.is_empty());
    let set = &node.data_sets[0];
    assert_eq!(set.observed_deletable, Some(true));
    assert_eq!(
        set.members
            .iter()
            .map(|member| &member.variable)
            .collect::<Vec<_>>(),
        members.iter().collect::<Vec<_>>()
    );
    assert!(matches!(
        set.members[2].binding(),
        Err(ng_proto_iec61850::engineering::selection::Error::MemberAccess)
    ));
    let duplicated = [
        ObservedDataSet {
            domain: "PlantDomain",
            logical_node: "LLN0",
            name: "Events",
            deletable: true,
            members: &members,
        },
        ObservedDataSet {
            domain: "PlantDomain",
            logical_node: "LLN0",
            name: "Events",
            deletable: false,
            members: &[],
        },
    ];
    assert!(matches!(
        Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                reports: &[],
                domains: &["PlantDomain"],
                fcds: &[],
                data_sets: &duplicated
            },
            Limits::default()
        ),
        Err(Error::Invalid("duplicate observed data set"))
    ));
    assert!(Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            reports: &[],
            domains: &["PlantDomain"],
            fcds: &[],
            data_sets: &sets
        },
        Limits {
            max_bytes: 128,
            ..Limits::default()
        }
    )
    .is_err());
    Ok(())
}

fn independent_rcb_vector(name: &str) -> Result<Vec<u8>, Box<dyn StdError>> {
    let fixture = include_str!("fixtures/mms_peer_r1_vectors.txt");
    let value = fixture
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .ok_or("independent RCB vector missing")?;
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?))
        .collect()
}

#[test]
fn independent_rcb_evidence_is_observed_and_keeps_foreign_dataset_owner_without_nameplate_inference(
) -> Result<(), Box<dyn StdError>> {
    for (kind, prefix) in [(Kind::Buffered, "rcb"), (Kind::Unbuffered, "urcb")] {
        let type_bytes = independent_rcb_vector(&format!("{prefix}_attributes_ed21_response"))?;
        let value_bytes = independent_rcb_vector(&format!("{prefix}_read_ed21_response"))?;
        let mut decode = DecodeBudget::new(DecodeLimits::default())?;
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = codec::decode(&type_bytes, codec::Limits::default(), &mut decode)?
        else {
            return Err("RCB type vector mismatch".into());
        };
        let mut decode = DecodeBudget::new(DecodeLimits::default())?;
        let Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } = codec::decode(&value_bytes, codec::Limits::default(), &mut decode)?
        else {
            return Err("RCB value vector mismatch".into());
        };
        let [AccessResult::Success(value)] = results.as_slice() else {
            return Err("RCB vector has no complete value".into());
        };
        let state = Layout::from_type(kind, &specification)?.read(value)?;
        let mut advanced = state;
        advanced.enabled = !state.enabled;
        advanced.reservation = state.reservation.map(|reserved| !reserved);
        advanced.sequence_number = state.sequence_number.wrapping_add(1);
        advanced.general_interrogation = !state.general_interrogation;
        advanced.owner = Some(b"other-client");
        assert!(state.configuration_matches(&advanced));
        for field in 0..8 {
            let mut changed = advanced;
            match field {
                0 => {
                    changed.kind = if kind == Kind::Buffered {
                        Kind::Unbuffered
                    } else {
                        Kind::Buffered
                    }
                }
                1 => changed.report_id = "changed",
                2 => changed.data_set = "Other/LN$Changed",
                3 => changed.conf_rev = state.conf_rev.wrapping_add(1),
                4 => changed.options.data_reference = !state.options.data_reference,
                5 => changed.buffer_time_ms = state.buffer_time_ms.wrapping_add(1),
                6 => changed.triggers.data_change = !state.triggers.data_change,
                _ => changed.integrity_period_ms = state.integrity_period_ms.wrapping_add(1),
            }
            assert!(!state.configuration_matches(&changed));
        }
        let reports = [ObservedReport {
            domain: "ReportDomain",
            logical_node: "GGIO9",
            name: "nativeRcb",
            kind,
            specification: &specification,
            value,
        }];
        let sets = [ObservedDataSet {
            domain: "SampleIEDDevice1",
            logical_node: "LLN0",
            name: "dataset1",
            deletable: false,
            members: &[],
        }];
        let model = Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                domains: &["ReportDomain", "SampleIEDDevice1"],
                fcds: &[],
                data_sets: &sets,
                reports: &reports,
            },
            Limits::default(),
        )?;
        let node = model.servers()[0]
            .device("ReportDomain")
            .and_then(|device| device.node("GGIO9"))
            .ok_or("RCB owner missing")?;
        assert!(node.declared_class.is_none());
        let report = &node.reports[0];
        assert_eq!(report.kind, kind);
        let target = report.data_set.as_ref().ok_or("dataset identity missing")?;
        assert_eq!(target.domain.as_ref(), "SampleIEDDevice1");
        assert_eq!(target.logical_node.as_ref(), "LLN0");
        let ReportEvidence::Observed(state) = &report.evidence else {
            return Err("actual RCB became a declaration".into());
        };
        assert!(!state.enabled);
        assert_eq!(
            state.reservation,
            if kind == Kind::Unbuffered {
                Some(false)
            } else {
                None
            }
        );
        assert!(state.owner.is_none());
        assert!(Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                domains: &["ReportDomain"],
                fcds: &[],
                data_sets: &[],
                reports: &reports
            },
            Limits::default()
        )
        .is_err());
    }
    Ok(())
}
