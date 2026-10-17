//! Actual EX read witnesses preserve wire order, failure and concrete array identity.

use ng_proto_iec61850::{
    engineering::{
        namespace::{
            observation::{ReadEvidence, SelectionEvidence, TypeEvidence},
            Limits as NamespaceLimits, Selection,
        },
        observation::{Error, Fcd, Input, Limits},
        FunctionalConstraint, MmsScalar, Model, NodeKind, PathComponent, ValueType,
    },
    error::ProtocolError,
    mms::{
        codec::{TypeComponent, TypeSpecification},
        data::{AccessError, AccessResult, Data},
    },
};
use std::{borrow::Cow, error::Error as StdError};

fn structure(
    fields: Vec<(&'static str, TypeSpecification<'static>)>,
) -> TypeSpecification<'static> {
    TypeSpecification::Structure {
        packed: false,
        components: fields
            .into_iter()
            .map(|(name, specification)| TypeComponent {
                name: Some(Cow::Borrowed(name)),
                specification,
            })
            .collect(),
    }
}

/// A closed directory proves no EX FCD while preserving an unobserved Read and exact selectors.
#[test]
fn complete_variable_directory_distinguishes_absent_ex_from_unobserved_types(
) -> Result<(), Box<dyn StdError>> {
    use ng_proto_iec61850::engineering::{
        directory::{Page, Stream},
        observation::Variables,
        work::Work,
    };
    let mut checkpoint = || Ok(());
    let mut work = Work::new(100_000, &mut checkpoint)?;
    let names = ["GGIO1$DC$NamPlt", "GGIO1$ST$Ind", "LLN0$EX$NamPlt"];
    let mut directory = Stream::new(32, 16384)?;
    directory.accept(
        Page {
            requested_after: None,
            names: &names,
            more_follows: false,
            continue_after: None,
        },
        &mut work,
    )?;
    let st = structure(vec![(
        "sub",
        TypeSpecification::Array {
            packed: false,
            elements: 2,
            element: Box::new(structure(vec![("stVal", TypeSpecification::Boolean)])),
        },
    )]);
    let dc = structure(vec![("vendor", TypeSpecification::VisibleString(-255))]);
    let ex = structure(vec![("ldNs", TypeSpecification::VisibleString(-255))]);
    let read = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
        "Core:2007B".into(),
    )]));
    let roots = [
        Fcd {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Dc,
            specification: &dc,
            read: None,
        },
        Fcd {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::St,
            specification: &st,
            read: None,
        },
        Fcd {
            domain: "IEDLD",
            logical_node: "LLN0",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &ex,
            read: Some(&read),
        },
    ];
    let directories = [Variables {
        domain: "IEDLD",
        stream: &directory,
    }];
    for closed in [false, true] {
        let model = Model::from_observations(
            Input {
                variable_directories: if closed { &directories } else { &[] },
                domains: &["IEDLD"],
                named_types: &[],
                fcds: &roots,
                data_sets: &[],
                reports: &[],
            },
            Limits::default(),
        )?;
        let mut path = [
            PathComponent {
                name: "Ind".into(),
                indices: Vec::new(),
            },
            PathComponent {
                name: "sub".into(),
                indices: vec![0],
            },
        ];
        let result = model.servers()[0].namespace_observations(
            Selection {
                domain: "IEDLD",
                logical_node: "GGIO1",
                object: &path,
            },
            NamespaceLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(result.data.read_evidence, ReadEvidence::Unobserved);
        assert!(result.data.value.is_none());
        if closed {
            assert!(matches!(
                result.data.type_evidence,
                TypeEvidence::FunctionalConstraintAbsent
            ));
            assert_eq!(result.data.selection, SelectionEvidence::Concrete);
            assert!(matches!(
                result.ln.type_evidence,
                TypeEvidence::FunctionalConstraintAbsent
            ));
            path[1].indices.clear();
            let template = model.servers()[0].namespace_observations(
                Selection {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: &path,
                },
                NamespaceLimits::default(),
                &mut || Ok(()),
            )?;
            assert_eq!(template.data.selection, SelectionEvidence::Required);
            path[1].indices = vec![2];
            let outside = model.servers()[0].namespace_observations(
                Selection {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: &path,
                },
                NamespaceLimits::default(),
                &mut || Ok(()),
            )?;
            assert_eq!(outside.data.selection, SelectionEvidence::Invalid);
        } else {
            assert!(matches!(
                result.data.type_evidence,
                TypeEvidence::Unobserved
            ));
        }
    }
    assert!(Model::from_observations(
        Input {
            variable_directories: &directories,
            domains: &["IEDLD"],
            named_types: &[],
            fcds: &roots[..2],
            data_sets: &[],
            reports: &[]
        },
        Limits::default()
    )
    .is_err());
    Ok(())
}

#[test]
fn read_type_quota_and_unsupported_representation_keep_distinct_categories(
) -> Result<(), Box<dyn StdError>> {
    let ex = structure(vec![("dataNs", TypeSpecification::VisibleString(-255))]);
    let read = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
        "Actual:2007B".into(),
    )]));
    let mut roots = [Fcd {
        domain: "Plant",
        logical_node: "GGIO1",
        object: "Ind",
        functional_constraint: FunctionalConstraint::Ex,
        specification: &ex,
        read: Some(&read),
    }];
    let mut found_read_type_quota = false;
    for max_bytes in (128..16384).step_by(16) {
        let result = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &["Plant"],
                named_types: &[],
                fcds: &roots,
                data_sets: &[],
                reports: &[],
            },
            Limits {
                max_bytes,
                ..Limits::default()
            },
        );
        if matches!(result, Err(Error::Limit("MMS type model bytes"))) {
            found_read_type_quota = true;
            break;
        }
    }
    assert!(
        found_read_type_quota,
        "successful native read type must preserve its quota category"
    );
    let mut packed = structure(vec![("dataNs", TypeSpecification::VisibleString(-255))]);
    let TypeSpecification::Structure { packed: flag, .. } = &mut packed else {
        return Err("structure setup".into());
    };
    *flag = true;
    roots[0].specification = &packed;
    assert!(matches!(
        Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &["Plant"],
                named_types: &[],
                fcds: &roots,
                data_sets: &[],
                reports: &[]
            },
            Limits::default()
        ),
        Err(Error::Unsupported("packed aggregate"))
    ));
    Ok(())
}

#[test]
fn actual_values_use_ex_wire_order_and_never_become_declarations() -> Result<(), Box<dyn StdError>>
{
    let dc = structure(vec![(
        "description",
        TypeSpecification::VisibleString(-255),
    )]);
    let ex = structure(vec![
        ("cdcNs", TypeSpecification::VisibleString(-255)),
        (
            "sub",
            TypeSpecification::Array {
                packed: false,
                elements: 2,
                element: Box::new(structure(vec![(
                    "dataNs",
                    TypeSpecification::VisibleString(-255),
                )])),
            },
        ),
        ("dataNs", TypeSpecification::VisibleString(-255)),
    ]);
    let read = AccessResult::Success(Data::Structure(vec![
        Data::VisibleString("CDC:2007B".into()),
        Data::Array(vec![
            Data::Structure(vec![Data::VisibleString("One:2020A".into())]),
            Data::Structure(vec![Data::VisibleString("Two:2020A".into())]),
        ]),
        Data::VisibleString("Data:2007B".into()),
    ]));
    let roots = [
        Fcd {
            domain: "Plant",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::Dc,
            specification: &dc,
            read: None,
        },
        Fcd {
            domain: "Plant",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &ex,
            read: Some(&read),
        },
    ];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            domains: &["Plant"],
            named_types: &[],
            fcds: &roots,
            data_sets: &[],
            reports: &[],
        },
        Limits::default(),
    )?;
    let server = &model.servers()[0];
    let path = [PathComponent {
        name: "Ind".into(),
        indices: vec![],
    }];
    let evidence = server.namespace_observations(
        Selection {
            domain: "Plant",
            logical_node: "GGIO1",
            object: &path,
        },
        NamespaceLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(
        evidence.data.value,
        Some(&Data::VisibleString("Data:2007B".into()))
    );
    assert_eq!(evidence.data.read_evidence, ReadEvidence::Success);
    assert_eq!(evidence.data.selection, SelectionEvidence::Concrete);
    assert!(matches!(
        evidence.data.type_evidence,
        TypeEvidence::Present { .. }
    ));
    assert_eq!(
        evidence.cdc.value,
        Some(&Data::VisibleString("CDC:2007B".into()))
    );
    assert!(matches!(
        evidence.ld.type_evidence,
        TypeEvidence::Unobserved
    ));
    assert!(matches!(
        evidence.ln.type_evidence,
        TypeEvidence::Unobserved
    ));
    let mut path = vec![
        PathComponent {
            name: "Ind".into(),
            indices: vec![],
        },
        PathComponent {
            name: "sub".into(),
            indices: vec![],
        },
    ];
    assert_eq!(
        server
            .namespace_observations(
                Selection {
                    domain: "Plant",
                    logical_node: "GGIO1",
                    object: &path
                },
                NamespaceLimits::default(),
                &mut || Ok(())
            )?
            .data
            .selection,
        SelectionEvidence::Required
    );
    path[1].indices.push(1);
    assert_eq!(
        server
            .namespace_observations(
                Selection {
                    domain: "Plant",
                    logical_node: "GGIO1",
                    object: &path
                },
                NamespaceLimits::default(),
                &mut || Ok(())
            )?
            .data
            .value,
        Some(&Data::VisibleString("Two:2020A".into()))
    );
    assert_eq!(
        server
            .namespace_declarations(
                Selection {
                    domain: "Plant",
                    logical_node: "GGIO1",
                    object: &path[..1]
                },
                NamespaceLimits::default(),
                &mut || Ok(())
            )?
            .data
            .values
            .len(),
        0
    );
    let original = server
        .device("Plant")
        .ok_or("domain")?
        .node("GGIO1")
        .ok_or("LN")?
        .object("Ind")
        .ok_or("DO")?;
    assert!(original.default_values.is_empty());
    assert_eq!(original.observed_reads.len(), 1);
    assert!(matches!(
        server.namespace_observations(
            Selection {
                domain: "Plant",
                logical_node: "GGIO1",
                object: &path
            },
            NamespaceLimits {
                max_work: 1,
                max_depth: 64
            },
            &mut || Ok(())
        ),
        Err(ProtocolError::LimitExceeded { .. })
    ));
    assert!(server
        .namespace_observations(
            Selection {
                domain: "Plant",
                logical_node: "GGIO1",
                object: &path
            },
            NamespaceLimits::default(),
            &mut || Err(ProtocolError::Cancelled)
        )
        .is_err());
    Ok(())
}

#[test]
fn access_failure_missing_type_and_wrong_returned_type_remain_distinct(
) -> Result<(), Box<dyn StdError>> {
    let ex = structure(vec![("dataNs", TypeSpecification::VisibleString(-255))]);
    let failure = AccessResult::Failure(AccessError::Other(1234));
    let path = [PathComponent {
        name: "Ind".into(),
        indices: vec![],
    }];
    for (read, expected) in [
        (None, ReadEvidence::Unobserved),
        (
            Some(&failure),
            ReadEvidence::Failure(AccessError::Other(1234)),
        ),
    ] {
        let roots = [Fcd {
            domain: "Plant",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &ex,
            read,
        }];
        let model = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &["Plant"],
                named_types: &[],
                fcds: &roots,
                data_sets: &[],
                reports: &[],
            },
            Limits::default(),
        )?;
        let evidence = model.servers()[0].namespace_observations(
            Selection {
                domain: "Plant",
                logical_node: "GGIO1",
                object: &path,
            },
            NamespaceLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(evidence.data.read_evidence, expected);
        assert!(matches!(
            evidence.data.type_evidence,
            TypeEvidence::Present { .. }
        ));
        assert_eq!(evidence.data.selection, SelectionEvidence::Concrete);
        assert!(evidence.data.value.is_none());
        assert!(matches!(
            evidence.cdc.type_evidence,
            TypeEvidence::AttributeAbsent
        ));
        assert_eq!(evidence.cdc.read_evidence, expected);
    }
    for read in [
        AccessResult::Success(Data::Structure(vec![Data::Boolean(true)])),
        AccessResult::Success(Data::Array(vec![Data::VisibleString("Wrong:2007B".into())])),
    ] {
        let roots = [Fcd {
            domain: "Plant",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &ex,
            read: Some(&read),
        }];
        assert!(matches!(
            Model::from_observations(
                Input {
                    variable_directories: &[],
                    domains: &["Plant"],
                    named_types: &[],
                    fcds: &roots,
                    data_sets: &[],
                    reports: &[]
                },
                Limits::default()
            ),
            Err(Error::Conflict(_))
        ));
    }
    Ok(())
}

#[test]
fn compact_type_absence_failure_and_invalid_indices_are_independent_facts(
) -> Result<(), Box<dyn StdError>> {
    let ex = structure(vec![(
        "sub",
        TypeSpecification::Array {
            packed: false,
            elements: 2,
            element: Box::new(structure(vec![("dataNs", TypeSpecification::Boolean)])),
        },
    )]);
    let success = AccessResult::Success(Data::Structure(vec![Data::Array(vec![
        Data::Structure(vec![Data::Boolean(true)]),
        Data::Structure(vec![Data::Boolean(false)]),
    ])]));
    let failure = AccessResult::Failure(AccessError::Other(1234));
    for (read, expected) in [
        (&success, ReadEvidence::Success),
        (&failure, ReadEvidence::Failure(AccessError::Other(1234))),
    ] {
        let roots = [Fcd {
            domain: "Plant",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &ex,
            read: Some(read),
        }];
        let model = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &["Plant"],
                named_types: &[],
                fcds: &roots,
                data_sets: &[],
                reports: &[],
            },
            Limits::default(),
        )?;
        for (indices, selection) in [
            (vec![], SelectionEvidence::Required),
            (vec![0], SelectionEvidence::Concrete),
            (vec![2], SelectionEvidence::Invalid),
            (vec![0, 0], SelectionEvidence::Invalid),
        ] {
            let path = [
                PathComponent {
                    name: "Ind".into(),
                    indices: vec![],
                },
                PathComponent {
                    name: "sub".into(),
                    indices,
                },
            ];
            let evidence = model.servers()[0].namespace_observations(
                Selection {
                    domain: "Plant",
                    logical_node: "GGIO1",
                    object: &path,
                },
                NamespaceLimits::default(),
                &mut || Ok(()),
            )?;
            assert_eq!(evidence.data.read_evidence, expected);
            assert_eq!(evidence.cdc.read_evidence, expected);
            assert_eq!(evidence.data.selection, selection);
            assert_eq!(evidence.cdc.selection, selection);
            let TypeEvidence::Present { node, projection } = evidence.data.type_evidence else {
                return Err("complete actual field type lost".into());
            };
            assert!(matches!(
                node.kind,
                NodeKind::Value(ValueType::Observed(MmsScalar::Boolean))
            ));
            assert_eq!(projection.functional_constraint, FunctionalConstraint::Ex);
            assert!(matches!(
                evidence.cdc.type_evidence,
                TypeEvidence::AttributeAbsent
            ));
            if expected == ReadEvidence::Success && selection == SelectionEvidence::Concrete {
                assert_eq!(evidence.data.value, Some(&Data::Boolean(true)));
            } else {
                assert!(evidence.data.value.is_none());
            }
        }
        let missing = [
            PathComponent {
                name: "Ind".into(),
                indices: vec![],
            },
            PathComponent {
                name: "missing".into(),
                indices: vec![],
            },
        ];
        let evidence = model.servers()[0].namespace_observations(
            Selection {
                domain: "Plant",
                logical_node: "GGIO1",
                object: &missing,
            },
            NamespaceLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(
            evidence.data.type_evidence,
            TypeEvidence::ScopeAbsent
        ));
        assert_eq!(evidence.data.read_evidence, expected);
        assert_eq!(evidence.data.selection, SelectionEvidence::Unavailable);
    }
    Ok(())
}

#[test]
fn declared_ex_fields_cannot_become_actual_mms_type_or_read_evidence(
) -> Result<(), Box<dyn StdError>> {
    let xml = br#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="declared-only"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="vendor" fc="DC" bType="VisString255"/></DOType><DOType id="Sps" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Declared:2007B</Val></DA><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType></DataTypeTemplates></SCL>"#;
    let model =
        ng_proto_iec61850::scl::Document::parse(xml, ng_proto_iec61850::scl::Limits::default())?
            .compile()?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: vec![],
    }];
    let evidence = model.servers()[0].namespace_observations(
        Selection {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: &path,
        },
        NamespaceLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(matches!(
        evidence.data.type_evidence,
        TypeEvidence::Unobserved
    ));
    assert_eq!(evidence.data.read_evidence, ReadEvidence::Unobserved);
    assert_eq!(evidence.data.selection, SelectionEvidence::Unavailable);
    assert!(evidence.data.value.is_none());
    Ok(())
}
