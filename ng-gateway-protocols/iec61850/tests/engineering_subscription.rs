//! Subscription compilation closes exact ownership and all observed member types.

use ng_proto_iec61850::{
    engineering::{
        observation::{Fcd, Input, Limits as ObservationLimits, ObservedDataSet},
        subscription::{Limits, Plan, Selection},
        FunctionalConstraint, Model,
    },
    error::ProtocolError,
    mms::{
        codec::{TypeComponent, TypeSpecification, VariableDefinition},
        model::Limits as TypeLimits,
    },
    scl::{Document, Limits as SclLimits},
};
use std::{borrow::Cow, error::Error};

fn declaration() -> Result<Model, Box<dyn Error>> {
    Ok(Document::parse(
        include_bytes!("fixtures/scl/engineering.scd"),
        SclLimits::default(),
    )?
    .compile()?)
}

/// These synthetic actual-wire descriptors validate compiler behavior, not IED certification.
fn observation(
    declaration: &Model,
    members: &[VariableDefinition<'_>],
) -> Result<Model, Box<dyn Error>> {
    observation_with_value(declaration, members, TypeSpecification::Boolean)
}

/// Keep native identities unchanged while varying one actual observed scalar.
fn observation_with_value(
    declaration: &Model,
    members: &[VariableDefinition<'_>],
    value: TypeSpecification<'_>,
) -> Result<Model, Box<dyn Error>> {
    let st = TypeSpecification::Structure {
        packed: false,
        components: vec![
            TypeComponent {
                name: Some(Cow::Borrowed("stVal")),
                specification: value,
            },
            TypeComponent {
                name: Some(Cow::Borrowed("q")),
                specification: TypeSpecification::BitString(13),
            },
            TypeComponent {
                name: Some(Cow::Borrowed("t")),
                specification: TypeSpecification::UtcTime,
            },
        ],
    };
    let mx = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some(Cow::Borrowed("mag")),
            specification: TypeSpecification::Array {
                packed: false,
                elements: 3,
                element: Box::new(TypeSpecification::Structure {
                    packed: false,
                    components: vec![TypeComponent {
                        name: Some(Cow::Borrowed("f")),
                        specification: TypeSpecification::FloatingPoint {
                            format_width: 32,
                            exponent_width: 8,
                        },
                    }],
                }),
            },
        }],
    };
    let domain = &declaration.servers()[0].logical_devices[0].domain;
    let fcds = [
        Fcd {
            read: None,
            domain,
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::St,
            specification: &st,
        },
        Fcd {
            read: None,
            domain,
            logical_node: "GGIO1",
            object: "Vector",
            functional_constraint: FunctionalConstraint::Mx,
            specification: &mx,
        },
    ];
    let data_sets = [ObservedDataSet {
        domain,
        logical_node: "LLN0",
        name: "Events",
        deletable: false,
        members,
    }];
    Ok(Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            domains: &[domain],
            fcds: &fcds,
            data_sets: &data_sets,
            reports: &[],
        },
        ObservationLimits::default(),
    )?)
}

fn members(model: &Model) -> Vec<VariableDefinition<'static>> {
    model.servers()[0].logical_devices[0].logical_nodes[0].data_sets[0]
        .members
        .iter()
        .map(|member| member.variable.clone())
        .collect()
}

fn selection() -> Selection<'static> {
    Selection {
        domain: "PlantDomain",
        control: "events",
        access_point: "Main",
        subnetwork: "Station",
    }
}

fn limits() -> Limits {
    Limits {
        max_work: 1024,
        types: TypeLimits {
            max_depth: 12,
            max_array_elements: 4096,
            max_bytes: 1024 * 1024,
        },
    }
}

/// Member and whole-FCD comparisons share one explicit mapping input and no SCL-derived edition.
#[test]
fn object_reference_members_require_the_same_mapping_as_complete_source_types(
) -> Result<(), Box<dyn Error>> {
    let source = std::str::from_utf8(include_bytes!("fixtures/scl/engineering.scd"))?
        .replace(
            "name=\"stVal\" fc=\"ST\" bType=\"BOOLEAN\"",
            "name=\"stVal\" fc=\"ST\" bType=\"ObjRef\"",
        )
        .replace("<Val>false</Val>", "<Val>PlantDomain/LLN0</Val>")
        .replace("<Val>true</Val>", "<Val>PlantDomain/LLN0</Val>");
    let declared = Document::parse(source.as_bytes(), SclLimits::default())?.compile()?;
    let actual = observation_with_value(
        &declared,
        &members(&declared),
        TypeSpecification::VisibleString(-129),
    )?;
    for (mapping, expected) in [
        (
            None,
            ng_proto_iec61850::engineering::comparison::Status::Unknown,
        ),
        (
            Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
            ng_proto_iec61850::engineering::comparison::Status::Agreement,
        ),
    ] {
        let result = Plan::compile(
            &declared.servers()[0],
            &actual.servers()[0],
            selection(),
            mapping,
            limits(),
            &mut 0,
            &mut || Ok(()),
        )?;
        assert_eq!(result.relationships[1].status, expected);
        assert_eq!(result.relationships[2].status, expected);
        assert_eq!(
            result.relationships[0].status,
            ng_proto_iec61850::engineering::comparison::Status::Unknown
        );
    }
    Ok(())
}

/// Equal native references cannot conceal a conflicting complete member type.
#[test]
fn known_declared_observed_type_conflict_cannot_compile_source_plan() -> Result<(), Box<dyn Error>>
{
    let declared = declaration()?;
    let actual = observation_with_value(
        &declared,
        &members(&declared),
        TypeSpecification::Integer(32),
    )?;
    assert!(matches!(
        Plan::compile(
            &declared.servers()[0],
            &actual.servers()[0],
            selection(),
            None,
            limits(),
            &mut 0,
            &mut || Ok(()),
        ),
        Err(ProtocolError::InvalidSchema {
            layer: "GOOSE subscription evidence",
            ..
        })
    ));
    Ok(())
}

#[test]
fn selected_source_keeps_exact_network_identity_repetitions_and_full_observed_types(
) -> Result<(), Box<dyn Error>> {
    let declared = declaration()?;
    let actual = observation(&declared, &members(&declared))?;
    let mut charge = 0;
    let plan = Plan::compile(
        &declared.servers()[0],
        &actual.servers()[0],
        selection(),
        None,
        limits(),
        &mut charge,
        &mut || Ok(()),
    )?;
    assert_eq!(plan.domain, "PlantDomain");
    assert_eq!(plan.control.go_id.as_ref(), "StationEvents");
    assert_eq!(plan.control.conf_rev, Some(7));
    assert_eq!(plan.address.access_point.as_ref(), "Main");
    assert_eq!(plan.address.subnetwork.as_ref(), "Station");
    assert_eq!(plan.address.minimum_time_ms.as_deref(), Some("4.125"));
    assert_eq!(plan.members.len(), 5);
    assert_eq!(plan.relationships.len(), 5);
    assert_eq!(
        plan.relationships[0].status,
        ng_proto_iec61850::engineering::comparison::Status::Unknown
    );
    assert_eq!(plan.relationships[0].unknown, 1);
    assert_eq!(
        plan.relationships[1].status,
        ng_proto_iec61850::engineering::comparison::Status::Agreement
    );
    assert_eq!(plan.relationships[2].status, plan.relationships[1].status);
    assert_eq!(
        plan.relationships[4].status,
        ng_proto_iec61850::engineering::comparison::Status::Unknown
    );
    assert!(plan.relationships[4].checked > 1);
    assert_eq!(
        plan.members[0],
        ng_proto_iec61850::mms::model::Shape::Bits(13)
    );
    assert_eq!(plan.members[1], plan.members[2]);
    assert_eq!(
        plan.declaration.members[1].variable,
        plan.declaration.members[2].variable
    );
    assert!(matches!(
        plan.members[4],
        ng_proto_iec61850::mms::model::Shape::Structure(_)
    ));
    assert!(charge > 0);
    Ok(())
}

/// A full FCD member checks a sibling even when an earlier scalar selection agrees.
#[test]
fn complete_member_relationship_rejects_a_conflicting_time_sibling() -> Result<(), Box<dyn Error>> {
    let text = std::str::from_utf8(include_bytes!("fixtures/scl/engineering.scd"))?.replace(
        "name=\"t\" fc=\"ST\" bType=\"Timestamp\"",
        "name=\"t\" fc=\"ST\" bType=\"BOOLEAN\"",
    );
    assert!(text.contains("name=\"t\" fc=\"ST\" bType=\"BOOLEAN\""));
    let declared = Document::parse(text.as_bytes(), SclLimits::default())?.compile()?;
    let actual = observation(&declared, &members(&declared))?;
    assert!(matches!(
        Plan::compile(
            &declared.servers()[0],
            &actual.servers()[0],
            selection(),
            None,
            limits(),
            &mut 0,
            &mut || Ok(())
        ),
        Err(ProtocolError::InvalidSchema {
            layer: "GOOSE subscription evidence",
            ..
        })
    ));
    Ok(())
}

#[test]
fn wrong_order_missing_duplicate_or_changed_array_selector_cannot_compile(
) -> Result<(), Box<dyn Error>> {
    let declared = declaration()?;
    for change in 0..3 {
        let mut actual_members = members(&declared);
        match change {
            0 => actual_members.swap(0, 1),
            1 => {
                actual_members.remove(2);
            }
            _ => {
                actual_members[3].alternate_access = None;
            }
        }
        let actual = observation(&declared, &actual_members)?;
        assert!(matches!(
            Plan::compile(
                &declared.servers()[0],
                &actual.servers()[0],
                selection(),
                None,
                limits(),
                &mut 0,
                &mut || Ok(())
            ),
            Err(ProtocolError::InvalidSchema {
                layer: "GOOSE subscription evidence",
                ..
            })
        ));
    }
    Ok(())
}

#[test]
fn declaration_only_and_implicit_or_foreign_network_selection_are_rejected(
) -> Result<(), Box<dyn Error>> {
    let declared = declaration()?;
    assert!(Plan::compile(
        &declared.servers()[0],
        &declared.servers()[0],
        selection(),
        None,
        limits(),
        &mut 0,
        &mut || Ok(())
    )
    .is_err());
    let actual = observation(&declared, &members(&declared))?;
    for selected in [
        Selection {
            access_point: "Monitor",
            ..selection()
        },
        Selection {
            subnetwork: "Other",
            ..selection()
        },
        Selection {
            control: "other",
            ..selection()
        },
        Selection {
            domain: "IED1LD0",
            ..selection()
        },
        Selection {
            access_point: "",
            ..selection()
        },
    ] {
        assert!(Plan::compile(
            &declared.servers()[0],
            &actual.servers()[0],
            selected,
            None,
            limits(),
            &mut 0,
            &mut || Ok(())
        )
        .is_err());
    }
    Ok(())
}

#[test]
fn lookup_and_complete_type_construction_have_separate_bounded_policies(
) -> Result<(), Box<dyn Error>> {
    let declared = declaration()?;
    let actual = observation(&declared, &members(&declared))?;
    let policy = Limits {
        max_work: 1,
        ..limits()
    };
    assert!(matches!(
        Plan::compile(
            &declared.servers()[0],
            &actual.servers()[0],
            selection(),
            None,
            policy,
            &mut 0,
            &mut || Ok(())
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "engineering construction work",
            ..
        })
    ));
    let policy = Limits {
        types: TypeLimits {
            max_bytes: 1,
            ..limits().types
        },
        ..limits()
    };
    assert!(matches!(
        Plan::compile(
            &declared.servers()[0],
            &actual.servers()[0],
            selection(),
            None,
            policy,
            &mut 0,
            &mut || Ok(())
        ),
        Err(ProtocolError::LimitExceeded { .. })
    ));
    Ok(())
}

/// Relationship quotas also fence the complete type traversal of every repeated slot.
#[test]
fn source_work_budget_includes_complete_member_type_construction() -> Result<(), Box<dyn Error>> {
    let declared = declaration()?;
    let actual = observation(&declared, &members(&declared))?;
    assert!(matches!(
        Plan::compile(
            &declared.servers()[0],
            &actual.servers()[0],
            selection(),
            None,
            Limits {
                max_work: 32,
                ..limits()
            },
            &mut 0,
            &mut || Ok(())
        ),
        Err(ProtocolError::LimitExceeded { .. })
    ));
    Ok(())
}

/// A late cancellation/deadline discards the whole plan, including complete retained types.
#[test]
fn source_compilation_checks_cancellation_and_deadline_through_its_last_type(
) -> Result<(), Box<dyn Error>> {
    let declared = declaration()?;
    let actual = observation(&declared, &members(&declared))?;
    let mut calls = 0usize;
    let _complete = Plan::compile(
        &declared.servers()[0],
        &actual.servers()[0],
        selection(),
        None,
        limits(),
        &mut 0,
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    assert!(calls > 20);
    for at in [1, calls / 2, calls] {
        for deadline in [false, true] {
            let mut checkpoint_calls = 0usize;
            let mut charge = 0usize;
            let result = Plan::compile(
                &declared.servers()[0],
                &actual.servers()[0],
                selection(),
                None,
                limits(),
                &mut charge,
                &mut || {
                    checkpoint_calls += 1;
                    if checkpoint_calls == at {
                        Err(if deadline {
                            ProtocolError::DeadlineExceeded
                        } else {
                            ProtocolError::Cancelled
                        })
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(matches!(
                (result, deadline),
                (Err(ProtocolError::Cancelled), false)
                    | (Err(ProtocolError::DeadlineExceeded), true)
            ));
            assert_eq!(checkpoint_calls, at);
            if at == calls {
                assert!(charge > 0);
            }
        }
    }
    Ok(())
}
