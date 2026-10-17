//! Independent source roles and exact declaration/observation comparison semantics.

use ng_proto_iec61850::{
    engineering::{
        comparison::{
            Comparison, Error as ComparisonError, Input as ComparisonInput,
            Limits as ComparisonLimits, Reason, Status,
        },
        mapping::Rules,
        observation::{Fcd, Input, Limits, ObservedDataSet},
        FunctionalConstraint, Model,
    },
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{ObjectName, TypeComponent, TypeSpecification, VariableDefinition},
    },
    scl::{Document, Limits as SclLimits},
};
use std::{borrow::Cow, error::Error};

const SOURCE: &str = include_str!("fixtures/scl/engineering.scd");

/// One domain's part declaration never grants representation agreement to another domain.
#[test]
fn object_reference_comparison_preserves_per_domain_mapping_and_exact_wire_bounds(
) -> Result<(), Box<dyn Error>> {
    let source = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4">
      <Header id="reference-mapping" nameStructure="IEDName"/>
      <IED name="IED1"><AccessPoint name="Main"><Server>
        <LDevice inst="LD0" ldName="PlantDomain"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice>
        <LDevice inst="LD1" ldName="OtherDomain"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice>
      </Server></AccessPoint></IED>
      <DataTypeTemplates>
        <LNodeType id="Zero" lnClass="LLN0"><DO name="GrRef" type="Reference"/></LNodeType>
        <DOType id="Reference" cdc="ORG"><DA name="setSrcRef" fc="SP" bType="ObjRef"/></DOType>
      </DataTypeTemplates>
    </SCL>"#;
    let declared = Document::parse(source.as_bytes(), SclLimits::default())?.compile()?;
    for (width, established) in [
        (-129, Status::Agreement),
        (129, Status::Conflict),
        (-65, Status::Conflict),
        (-255, Status::Conflict),
    ] {
        let specification = TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some("setSrcRef".into()),
                specification: TypeSpecification::VisibleString(width),
            }],
        };
        let fcds = ["PlantDomain", "OtherDomain"].map(|domain| Fcd {
            read: None,
            domain,
            logical_node: "LLN0",
            object: "GrRef",
            functional_constraint: FunctionalConstraint::Sp,
            specification: &specification,
        });
        let observed = Model::from_observations(
            Input {
                variable_directories: &[],
                named_types: &[],
                domains: &["PlantDomain", "OtherDomain"],
                fcds: &fcds,
                data_sets: &[],
                reports: &[],
            },
            Limits::default(),
        )?;
        for mappings in [
            [Some(Rules::Iec81Edition2), None],
            [None, Some(Rules::Iec81Edition2)],
        ] {
            let result = Comparison::new(
                ComparisonInput {
                    declaration: &declared.servers()[0],
                    observation: &observed.servers()[0],
                    domains: &["PlantDomain", "OtherDomain"],
                    mappings: &mappings,
                },
                ComparisonLimits::default(),
                &mut || Ok(()),
            )?;
            for (domain, mapping) in ["PlantDomain", "OtherDomain"].into_iter().zip(mappings) {
                let fact = result
                    .findings()
                    .iter()
                    .find(|fact| {
                        fact.location.domain == domain
                            && fact.location.path.as_ref() == ["GrRef", "setSrcRef"]
                            && fact.reason == Reason::Representation
                    })
                    .ok_or("scoped object reference representation")?;
                assert_eq!(
                    fact.status,
                    if mapping.is_some() {
                        established
                    } else {
                        Status::Unknown
                    }
                );
            }
        }
        assert!(matches!(
            Comparison::new(
                ComparisonInput {
                    declaration: &declared.servers()[0],
                    observation: &observed.servers()[0],
                    domains: &["PlantDomain", "OtherDomain"],
                    mappings: &[Some(Rules::Iec81Edition2)],
                },
                ComparisonLimits::default(),
                &mut || Ok(()),
            ),
            Err(ComparisonError::Invalid("selection or limits"))
        ));
    }
    Ok(())
}

/// Unresolved declaration extents cannot become either agreement or a fabricated zero conflict.
#[test]
fn symbolic_unknown_and_known_array_lengths_have_distinct_comparison_statuses(
) -> Result<(), Box<dyn Error>> {
    let known = include_str!("fixtures/scl/symbolic.scd");
    let unknown = known
        .replace("<Val>2</Val>", "")
        .replace("<DAI name=\"numOfHar\"><Val>3</Val></DAI>", "");
    for (source, count, expected) in [
        (unknown.as_str(), 1, Status::Unknown),
        (unknown.as_str(), 3, Status::Unknown),
        (known, 3, Status::Agreement),
        (known, 4, Status::Conflict),
    ] {
        let declared = Document::parse(source.as_bytes(), SclLimits::default())?.compile()?;
        let specification = TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some("mag".into()),
                specification: TypeSpecification::Array {
                    packed: false,
                    elements: count,
                    element: Box::new(TypeSpecification::Structure {
                        packed: false,
                        components: vec![TypeComponent {
                            name: Some("f".into()),
                            specification: TypeSpecification::FloatingPoint {
                                format_width: 32,
                                exponent_width: 8,
                            },
                        }],
                    }),
                },
            }],
        };
        let fcds = [Fcd {
            read: None,
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: "Vector",
            functional_constraint: FunctionalConstraint::Mx,
            specification: &specification,
        }];
        let observed = Model::from_observations(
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
        let comparison = Comparison::new(
            ComparisonInput {
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domains: &["PlantDomain"],
                mappings: &[None],
            },
            ComparisonLimits::default(),
            &mut || Ok(()),
        )?;
        let finding = comparison
            .findings()
            .iter()
            .find(|finding| {
                finding.reason == Reason::ArrayDimensions
                    && finding.location.path.as_ref() == ["Vector", "mag"]
            })
            .ok_or("array extent finding")?;
        assert_eq!(finding.status, expected);
    }
    Ok(())
}

/// Actual status attributes do not establish a declared CDC, LN class or Edition.
fn observation(value: TypeSpecification<'static>) -> Result<Model, Box<dyn Error>> {
    let root = TypeSpecification::Structure {
        packed: false,
        components: vec![
            TypeComponent {
                name: Some(Cow::Borrowed("stVal")),
                specification: value,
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
    from_parts(&root, &[])
}

fn from_parts(
    root: &TypeSpecification<'_>,
    data_sets: &[ObservedDataSet<'_, '_>],
) -> Result<Model, Box<dyn Error>> {
    let fcds = [Fcd {
        read: None,
        domain: "PlantDomain",
        logical_node: "GGIO1",
        object: "Ind",
        functional_constraint: FunctionalConstraint::St,
        specification: root,
    }];
    Ok(Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            domains: &["PlantDomain"],
            fcds: &fcds,
            data_sets,
            reports: &[],
        },
        Limits::default(),
    )?)
}

/// Positive fixed length must not acquire negative maximum-length semantics.
#[test]
fn fixed_and_maximum_string_lengths_are_distinct_facts() -> Result<(), Box<dyn Error>> {
    for (wire_length, expected) in [
        (-65, Status::Agreement),
        (65, Status::Unknown),
        (-32, Status::Conflict),
    ] {
        let source = SOURCE.replace("bType=\"BOOLEAN\"", "bType=\"VisString65\"");
        let declared = Document::parse(source.as_bytes(), SclLimits::default())?.compile()?;
        let observed = observation(TypeSpecification::VisibleString(wire_length))?;
        let result = Comparison::new(
            ComparisonInput {
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domains: &["PlantDomain"],
                mappings: &[None],
            },
            ComparisonLimits::default(),
            &mut || Ok(()),
        )?;
        let fact = result
            .findings()
            .iter()
            .find(|fact| {
                fact.reason == Reason::Representation
                    && fact.location.path.as_ref() == ["Ind", "stVal"]
            })
            .ok_or("string comparison")?;
        assert_eq!(fact.status, expected, "wire length {wire_length}");
    }
    Ok(())
}

/// Shape disagreement does not conceal the independently agreeing element representation.
#[test]
fn anonymous_array_shape_is_compared_without_element_expansion() -> Result<(), Box<dyn Error>> {
    let declared = Document::parse(SOURCE.as_bytes(), SclLimits::default())?.compile()?;
    let root = TypeSpecification::Array {
        packed: false,
        elements: 2,
        element: Box::new(TypeSpecification::Array {
            packed: true,
            elements: 3,
            element: Box::new(TypeSpecification::Structure {
                packed: false,
                components: vec![TypeComponent {
                    name: Some("stVal".into()),
                    specification: TypeSpecification::Boolean,
                }],
            }),
        }),
    };
    let observed = from_parts(&root, &[])?;
    let result = Comparison::new(
        ComparisonInput {
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domains: &["PlantDomain"],
            mappings: &[None],
        },
        ComparisonLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(result
        .findings()
        .iter()
        .any(|fact| fact.location.path.as_ref() == ["Ind"]
            && fact.reason == Reason::ArrayDimensions
            && fact.status == Status::Conflict));
    assert!(result
        .findings()
        .iter()
        .any(|fact| fact.location.path.as_ref() == ["Ind"]
            && fact.reason == Reason::Representation
            && fact.status == Status::Agreement));
    assert!(result.findings().len() < 64);
    Ok(())
}

/// Duplicate native slots and full selectors are compared in order, not deduplicated.
#[test]
fn ordered_members_retain_duplicates_and_complete_alternate_access() -> Result<(), Box<dyn Error>> {
    let declared = Document::parse(SOURCE.as_bytes(), SclLimits::default())?.compile()?;
    let declared_set = &declared.servers()[0]
        .device("PlantDomain")
        .ok_or("declared domain")?
        .node("LLN0")
        .ok_or("declared LN")?
        .data_sets[0];
    let mut members = declared_set
        .members
        .iter()
        .map(|member| member.variable.clone())
        .collect::<Vec<_>>();
    // Replace one of the repeated stVal slots with a scoped range aggregate of the same owner.
    members[2] = VariableDefinition {
        name: ObjectName::Association("GGIO1$ST$Ind$stVal".into()),
        alternate_access: Some(AlternateAccess {
            entries: vec![Entry {
                component_name: Some("selected".into()),
                selection: Selection::IndexRange {
                    low_index: 0,
                    count: 2,
                },
                nested: Some(AlternateAccess {
                    entries: vec![Entry {
                        component_name: None,
                        selection: Selection::AllElements,
                        nested: None,
                    }],
                }),
            }],
        }),
    };
    let sets = [ObservedDataSet {
        domain: "PlantDomain",
        logical_node: "LLN0",
        name: "Events",
        deletable: false,
        members: &members,
    }];
    let root = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("stVal".into()),
            specification: TypeSpecification::Boolean,
        }],
    };
    let observed = from_parts(&root, &sets)?;
    let result = Comparison::new(
        ComparisonInput {
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domains: &["PlantDomain"],
            mappings: &[None],
        },
        ComparisonLimits::default(),
        &mut || Ok(()),
    )?;
    let slots = result
        .findings()
        .iter()
        .filter(|fact| fact.reason == Reason::Member)
        .collect::<Vec<_>>();
    assert_eq!(slots.len(), 5);
    assert_eq!(slots[1].status, Status::Agreement);
    assert_eq!(slots[2].location.member_index, Some(2));
    assert_eq!(slots[2].status, Status::Conflict);
    assert_eq!(slots[3].status, Status::Agreement);
    Ok(())
}

/// Explicit source roles and selected exact domains cannot be inferred or silently substituted.
#[test]
fn wrong_source_roles_and_unknown_or_duplicate_domains_are_rejected() -> Result<(), Box<dyn Error>>
{
    let declared = Document::parse(SOURCE.as_bytes(), SclLimits::default())?.compile()?;
    let observed = observation(TypeSpecification::Boolean)?;
    assert!(Comparison::new(
        ComparisonInput {
            declaration: &observed.servers()[0],
            observation: &declared.servers()[0],
            domains: &["PlantDomain"],
            mappings: &[None],
        },
        ComparisonLimits::default(),
        &mut || Ok(())
    )
    .is_err());
    for domains in [
        &["Other"][..],
        &["PlantDomain", "PlantDomain"],
        &["Plant.Domain"],
    ] {
        assert!(Comparison::new(
            ComparisonInput {
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domains,
                mappings: &vec![None; domains.len()],
            },
            ComparisonLimits::default(),
            &mut || Ok(())
        )
        .is_err());
    }
    Ok(())
}

/// Agreement applies only to compared representations, never to unobservable nameplates.
#[test]
fn comparison_keeps_representation_agreement_and_unknown_nameplates_separate(
) -> Result<(), Box<dyn Error>> {
    let declared = Document::parse(SOURCE.as_bytes(), SclLimits::default())?.compile()?;
    let observed = observation(TypeSpecification::Boolean)?;
    let report = Comparison::new(
        ComparisonInput {
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domains: &["PlantDomain"],
            mappings: &[None],
        },
        ComparisonLimits::default(),
        &mut || Ok(()),
    )?;
    let value = report
        .findings()
        .iter()
        .find(|finding| finding.location.path.as_ref() == ["Ind", "stVal"])
        .ok_or("status comparison absent")?;
    assert_eq!(value.status, Status::Agreement);
    assert!(report
        .findings()
        .iter()
        .any(|finding| finding.status == Status::Unknown && finding.reason == Reason::IedName));
    assert!(report
        .findings()
        .iter()
        .any(|finding| finding.status == Status::DeclaredOnly));
    Ok(())
}

/// A native integer is a concrete conflict with a declared boolean, not a coercion.
#[test]
fn comparison_reports_exact_type_conflict_and_enforces_work_and_storage_limits(
) -> Result<(), Box<dyn Error>> {
    let declared = Document::parse(SOURCE.as_bytes(), SclLimits::default())?.compile()?;
    let observed = observation(TypeSpecification::Integer(32))?;
    let input = ComparisonInput {
        declaration: &declared.servers()[0],
        observation: &observed.servers()[0],
        domains: &["PlantDomain"],
        mappings: &[None],
    };
    let report = Comparison::new(input, ComparisonLimits::default(), &mut || Ok(()))?;
    assert!(report
        .findings()
        .iter()
        .any(|finding| finding.location.path.as_ref() == ["Ind", "stVal"]
            && finding.status == Status::Conflict
            && finding.reason == Reason::Representation));
    for limits in [
        ComparisonLimits {
            max_items: 1,
            ..ComparisonLimits::default()
        },
        ComparisonLimits {
            max_bytes: 1,
            ..ComparisonLimits::default()
        },
        ComparisonLimits {
            max_work: 1,
            ..ComparisonLimits::default()
        },
    ] {
        assert!(Comparison::new(input, limits, &mut || Ok(())).is_err());
    }
    Ok(())
}

/// Host cancellation/deadline checkpoints reject the whole diagnostic during traversal.
#[test]
fn cancellation_and_deadline_never_return_a_partial_comparison() -> Result<(), Box<dyn Error>> {
    let declared = Document::parse(SOURCE.as_bytes(), SclLimits::default())?.compile()?;
    let observed = observation(TypeSpecification::Boolean)?;
    let input = ComparisonInput {
        declaration: &declared.servers()[0],
        observation: &observed.servers()[0],
        domains: &["PlantDomain"],
        mappings: &[None],
    };
    let mut calls = 0;
    let cancelled = Comparison::new(input, ComparisonLimits::default(), &mut || {
        calls += 1;
        if calls == 4 {
            Err(ComparisonError::Cancelled)
        } else {
            Ok(())
        }
    });
    assert!(matches!(cancelled, Err(ComparisonError::Cancelled)));
    assert_eq!(calls, 4);
    assert!(matches!(
        Comparison::new(input, ComparisonLimits::default(), &mut || Err(
            ComparisonError::Deadline
        )),
        Err(ComparisonError::Deadline)
    ));
    assert!(Comparison::new(input, ComparisonLimits::default(), &mut || Ok(())).is_ok());
    Ok(())
}

/// A supported semantic struct mapping needs profile evidence, not a false primitive conflict.
#[test]
fn physical_address_struct_mapping_remains_unknown_without_a_mapping_profile(
) -> Result<(), Box<dyn Error>> {
    let source = SOURCE
        .replace("bType=\"BOOLEAN\"", "bType=\"PhyComAddr\"")
        .replace("<Val>false</Val>", "")
        .replace("<Val>true</Val>", "");
    let declared = Document::parse(source.as_bytes(), SclLimits::default())?.compile()?;
    let observed = observation(TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("Addr".into()),
            specification: TypeSpecification::OctetString(6),
        }],
    })?;
    let result = Comparison::new(
        ComparisonInput {
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domains: &["PlantDomain"],
            mappings: &[None],
        },
        ComparisonLimits::default(),
        &mut || Ok(()),
    )?;
    let fact = result
        .findings()
        .iter()
        .find(|fact| {
            fact.location.path.as_ref() == ["Ind", "stVal"] && fact.reason == Reason::Representation
        })
        .ok_or("physical address comparison")?;
    assert_eq!(fact.status, Status::Unknown);
    Ok(())
}
