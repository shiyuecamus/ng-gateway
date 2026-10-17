use ng_proto_iec61850::{
    engineering::{
        observation::{Fcd, Input, Limits as ObservationLimits},
        FunctionalConstraint, Model,
    },
    mms::{
        codec::{TypeComponent, TypeSpecification},
        data::{AccessResult, Data},
    },
    nsd::{
        namespace::Rules,
        presence::RuleSet,
        profile::{
            Conflict as OwnerConflict, Edition as OwnerEdition, Originals as OwnerOriginals,
        },
        qualification::DeviceInput,
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Limits, Role,
    },
    scl::{Document as Scl, Limits as SclLimits},
};
use std::{borrow::Cow, error::Error as StdError};

type TestResult = Result<(), Box<dyn StdError>>;
const NSD: &str = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Vendor" version="2020" revision="A" namespaceType="private"><DependsOn id="IEC 61850-7-2" version="2007" revision="B"/><BasicTypes><BasicType name="VisString255"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="EX"/></FunctionalConstraints><CDCs><CDC name="LPL"><DataAttribute name="ldNs" type="VisString255" fc="EX"/><DataAttribute name="lnNs" type="VisString255" fc="EX"/><DataAttribute name="dataNs" type="VisString255" fc="EX"/><DataAttribute name="cdcNs" type="VisString255" fc="EX"/></CDC></CDCs><LNClasses><LNClass name="LLN0"><DataObject name="NamPlt" type="LPL"/></LNClass><LNClass name="GGIO"><DataObject name="NamPlt" type="LPL"/></LNClass></LNClasses></NS>"#;
const STANDARD: &str = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B"><PresenceConditions><PresenceCondition name="M"/></PresenceConditions></NS>"#;

/// Root status derives from complete bilateral GrRef absence, never LPHD cardinality.
#[test]
fn root_logical_device_presence_requires_closed_actual_and_declared_hierarchy() -> TestResult {
    let standard = Document::parse(
        STANDARD
            .replace(
                "<PresenceCondition name=\"M\"/>",
                "<PresenceCondition name=\"M\"/><PresenceCondition name=\"O\"/><PresenceCondition name=\"MOrootLD\"/>",
            )
            .as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    for missing in [false, true] {
        let xml = NSD.replace(
            "<LNClass name=\"LLN0\"><DataObject name=\"NamPlt\" type=\"LPL\"/>",
            if missing {
                "<LNClass name=\"LLN0\"><DataObject name=\"NamPlt\" type=\"LPL\"/><DataObject name=\"Health\" type=\"LPL\" presCond=\"MOrootLD\"/>"
            } else {
                "<LNClass name=\"LLN0\"><DataObject name=\"NamPlt\" type=\"LPL\" presCond=\"MOrootLD\"/>"
            },
        );
        let xml = xml.replace(
            "</LNClass><LNClass name=\"GGIO\">",
            "<DataObject name=\"GrRef\" type=\"LPL\" presCond=\"O\"/></LNClass><LNClass name=\"GGIO\">",
        );
        let vendor = Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?;
        let set =
            NamespaceSet::resolve([&vendor, &standard], [], SetLimits::default(), &mut || {
                Ok(())
            })?;
        for (closed, with_parent) in [(false, false), (true, false), (true, true)] {
            let declared = declaration(with_parent)?;
            let observed = observation_values(
                "Vendor:2020A",
                "Vendor:2020A",
                true,
                -255,
                None,
                "GGIO1",
                closed,
            )?;
            let mut checkpoints = 0usize;
            let result = set.qualify_logical_device(
                DeviceInput {
                    mapping: None,
                    declaration: &declared.servers()[0],
                    observation: &observed.servers()[0],
                    domain: "ILD",
                    rules: Rules::Iec71Edition2,
                    actual_rules: Some(Rules::Iec71Edition2),
                    presence_rules: RuleSet::Tr9010Edition1,
                    substitution: &[],
                },
                SetLimits::default(),
                &mut || {
                    checkpoints += 1;
                    Ok(())
                },
            )?;
            let membership = result.declaration().logical_nodes[0]
                .membership
                .as_ref()
                .ok_or("LLN0 membership absent")?;
            match (closed, missing, with_parent) {
                (false, _, _) | (_, _, true) => assert!(matches!(
                    membership.presence,
                    ng_proto_iec61850::nsd::presence::Assessment::Indeterminate
                )),
                (true, false, false) => assert!(matches!(
                    membership.presence,
                    ng_proto_iec61850::nsd::presence::Assessment::Satisfied
                )),
                (true, true, false) => assert!(matches!(
                    membership.presence,
                    ng_proto_iec61850::nsd::presence::Assessment::Violated {
                        violation: ng_proto_iec61850::nsd::presence::Violation::Missing,
                        ..
                    }
                )),
            }
            for limits in [
                SetLimits {
                    max_work: 1,
                    ..SetLimits::default()
                },
                SetLimits {
                    max_bytes: set.reserved_bytes() + 1,
                    ..SetLimits::default()
                },
            ] {
                assert!(set
                    .qualify_logical_device(
                        DeviceInput {
                            mapping: None,
                            declaration: &declared.servers()[0],
                            observation: &observed.servers()[0],
                            domain: "ILD",
                            rules: Rules::Iec71Edition2,
                            actual_rules: Some(Rules::Iec71Edition2),
                            presence_rules: RuleSet::Tr9010Edition1,
                            substitution: &[],
                        },
                        limits,
                        &mut || Ok(())
                    )
                    .is_err());
            }
            let mut current = 0;
            assert!(matches!(
                set.qualify_logical_device(
                    DeviceInput {
                        mapping: None,
                        declaration: &declared.servers()[0],
                        observation: &observed.servers()[0],
                        domain: "ILD",
                        rules: Rules::Iec71Edition2,
                        actual_rules: Some(Rules::Iec71Edition2),
                        presence_rules: RuleSet::Tr9010Edition1,
                        substitution: &[],
                    },
                    SetLimits::default(),
                    &mut || {
                        current += 1;
                        if current == checkpoints {
                            Err(Error::Cancelled)
                        } else {
                            Ok(())
                        }
                    }
                ),
                Err(
                    ng_proto_iec61850::nsd::qualification::QualificationError::Namespace(
                        Error::Cancelled
                    )
                )
            ));
        }
    }
    Ok(())
}

/// A cited PICS support statement needs exact scope and complete actual directory evidence.
#[test]
fn pics_substitution_presence_never_defaults_from_absent_fields_or_unrecorded_support() -> TestResult
{
    let vendor_xml = NSD.replace("</CDC></CDCs>", "<DataAttribute name=\"subEna\" type=\"BOOLEAN\" fc=\"SV\" presCond=\"MFsubst\"/></CDC></CDCs>").replace("<FunctionalConstraint abbreviation=\"EX\"/>", "<FunctionalConstraint abbreviation=\"EX\"/><FunctionalConstraint abbreviation=\"SV\"/>").replace("<BasicType name=\"VisString255\"/>", "<BasicType name=\"VisString255\"/><BasicType name=\"BOOLEAN\"/>");
    let standard_xml = STANDARD.replace(
        "<PresenceCondition name=\"M\"/>",
        "<PresenceCondition name=\"M\"/><PresenceCondition name=\"MFsubst\"/>",
    );
    let vendor = Document::parse(
        vendor_xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let standard = Document::parse(
        standard_xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&vendor, &standard], [], SetLimits::default(), &mut || {
        Ok(())
    })?;
    let declared = declaration(false)?;
    let path = [ng_proto_iec61850::engineering::PathComponent {
        name: "NamPlt".into(),
        indices: vec![],
    }];
    let scopes = ["LLN0", "GGIO1"].map(|logical_node| ng_proto_iec61850::nsd::profile::Object {
        domain: "ILD",
        logical_node,
        path: path
            .iter()
            .map(|part| ng_proto_iec61850::engineering::PathComponent {
                name: part.name.clone(),
                indices: part.indices.clone(),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    });
    for (closed, support, present, conflict, unknown) in [
        (
            true,
            ng_proto_iec61850::nsd::profile::Support::Unsupported,
            true,
            false,
            false,
        ),
        (
            true,
            ng_proto_iec61850::nsd::profile::Support::Supported,
            true,
            true,
            false,
        ),
        (
            false,
            ng_proto_iec61850::nsd::profile::Support::Unsupported,
            true,
            false,
            true,
        ),
        (
            true,
            ng_proto_iec61850::nsd::profile::Support::Unsupported,
            false,
            false,
            true,
        ),
    ] {
        let observed = observation_values(
            "Vendor:2020A",
            "Vendor:2020A",
            true,
            -255,
            None,
            "GGIO1",
            closed,
        )?;
        let declarations = [ng_proto_iec61850::nsd::profile::Substitution {
            support,
            source: [4; 32],
            locator: "PICS S17; server",
            objects: scopes
                .iter()
                .map(|object| ng_proto_iec61850::nsd::profile::Object {
                    domain: object.domain,
                    logical_node: object.logical_node,
                    path: object
                        .path
                        .iter()
                        .map(|part| ng_proto_iec61850::engineering::PathComponent {
                            name: part.name.clone(),
                            indices: part.indices.clone(),
                        })
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        }];
        let qualified = set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: if present { &declarations } else { &[] },
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: Some(Rules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(qualified.conflict(), conflict);
        assert_eq!(qualified.unresolved(), unknown);
        assert_eq!(qualified.complete(), !conflict && !unknown);
    }
    let observed = observation_profile(
        "Vendor:2020A",
        "Vendor:2020A",
        true,
        -255,
        None,
        "GGIO1",
        ObservationProfile {
            closed_directory: true,
            observed_sv: true,
        },
    )?;
    let declarations = [ng_proto_iec61850::nsd::profile::Substitution {
        support: ng_proto_iec61850::nsd::profile::Support::Unsupported,
        source: [4; 32],
        locator: "PICS S17/server",
        objects: scopes
            .iter()
            .map(|object| ng_proto_iec61850::nsd::profile::Object {
                domain: object.domain,
                logical_node: object.logical_node,
                path: object
                    .path
                    .iter()
                    .map(|part| ng_proto_iec61850::engineering::PathComponent {
                        name: part.name.clone(),
                        indices: part.indices.clone(),
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    }];
    let conflict = set.qualify_logical_device(
        DeviceInput {
            mapping: None,
            substitution: &declarations,
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domain: "ILD",
            rules: Rules::Iec71Edition2,
            actual_rules: Some(Rules::Iec71Edition2),
            presence_rules: RuleSet::Tr9010Edition1,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(conflict.conflict(), "PICS Unsupported conflicts with an observed SV projection despite absent declared SV fields");
    assert!(conflict
        .declaration()
        .logical_nodes
        .iter()
        .flat_map(|node| &node.objects)
        .flat_map(|object| &object.scopes)
        .any(|scope| matches!(
            scope.substitution,
            ng_proto_iec61850::nsd::profile::SubstitutionEvidence::Declared {
                support: ng_proto_iec61850::nsd::profile::Support::Unsupported,
                observed_sv: true,
                ..
            }
        )));
    let observed = observation_profile(
        "Vendor:2020A",
        "Vendor:2020A",
        true,
        -255,
        None,
        "GGIO1",
        ObservationProfile {
            closed_directory: true,
            observed_sv: false,
        },
    )?;
    let declarations =
        ["LLN0", "GGIO1"].map(
            |logical_node| ng_proto_iec61850::nsd::profile::Substitution {
                support: ng_proto_iec61850::nsd::profile::Support::Unsupported,
                source: [4; 32],
                locator: if logical_node == "LLN0" {
                    "PICS/LLN0"
                } else {
                    "PICS/GGIO1"
                },
                objects: vec![ng_proto_iec61850::nsd::profile::Object {
                    domain: "ILD",
                    logical_node,
                    path: vec![ng_proto_iec61850::engineering::PathComponent {
                        name: "NamPlt".into(),
                        indices: vec![],
                    }]
                    .into_boxed_slice(),
                }]
                .into_boxed_slice(),
            },
        );
    let qualified = set.qualify_logical_device(
        DeviceInput {
            mapping: None,
            substitution: &declarations,
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domain: "ILD",
            rules: Rules::Iec71Edition2,
            actual_rules: Some(Rules::Iec71Edition2),
            presence_rules: RuleSet::Tr9010Edition1,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(qualified.complete());
    assert_eq!(
        qualified.declaration().logical_nodes[0].objects[0].scopes[0]
            .substitution_locator
            .as_deref(),
        Some("PICS/LLN0")
    );
    assert_eq!(
        qualified.declaration().logical_nodes[1].objects[0].scopes[0]
            .substitution_locator
            .as_deref(),
        Some("PICS/GGIO1")
    );
    let input = || DeviceInput {
        mapping: None,
        substitution: &declarations,
        declaration: &declared.servers()[0],
        observation: &observed.servers()[0],
        domain: "ILD",
        rules: Rules::Iec71Edition2,
        actual_rules: Some(Rules::Iec71Edition2),
        presence_rules: RuleSet::Tr9010Edition1,
    };
    let baseline = set.qualify_logical_device(input(), SetLimits::default(), &mut || Ok(()))?;
    for limits in [
        SetLimits {
            max_work: baseline.work_used - 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: baseline.reserved_bytes - 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.qualify_logical_device(input(), limits, &mut || Ok(())),
            Err(
                ng_proto_iec61850::nsd::qualification::QualificationError::Namespace(
                    Error::Capacity { .. }
                )
            )
        ));
    }
    let mut count = 0;
    set.qualify_logical_device(input(), SetLimits::default(), &mut || {
        count += 1;
        Ok(())
    })?;
    let mut current = 0;
    assert!(matches!(
        set.qualify_logical_device(input(), SetLimits::default(), &mut || {
            current += 1;
            if current == count {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(ng_proto_iec61850::nsd::qualification::QualificationError::Namespace(Error::Cancelled))
    ));
    for name in ["ForeignObject", "NamPlt.dataNs"] {
        let path = vec![ng_proto_iec61850::engineering::PathComponent {
            name: name.into(),
            indices: vec![],
        }]
        .into_boxed_slice();
        let wrong = [ng_proto_iec61850::nsd::profile::Substitution {
            support: ng_proto_iec61850::nsd::profile::Support::Unsupported,
            source: [4; 32],
            locator: "PICS/wrong",
            objects: vec![ng_proto_iec61850::nsd::profile::Object {
                domain: "ILD",
                logical_node: "GGIO1",
                path,
            }]
            .into_boxed_slice(),
        }];
        let result = set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: &wrong,
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: Some(Rules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1,
            },
            SetLimits::default(),
            &mut || Ok(()),
        );
        assert!(matches!(
            result,
            Err(
                ng_proto_iec61850::nsd::qualification::QualificationError::Namespace(
                    Error::Reference { .. }
                )
            )
        ));
    }
    Ok(())
}

/// Documentary indices add compact effective positions without inventing or expanding array elements.
#[test]
fn pics_array_positions_preserve_uncovered_templates_and_reject_overlapping_scopes() -> TestResult {
    let vendor_xml = NSD.replace(r#"<CDC name="LPL">"#, r#"<CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/><DataAttribute name="subEna" type="BOOLEAN" fc="SV" presCond="MFsubst"/></CDC><CDC name="LPL"><SubDataObject name="sub" type="SPS" isArray="true" sizeAttribute="width"/><DataAttribute name="width" type="INT32" fc="CF" presCond="O"/>"#).replace(r#"<FunctionalConstraint abbreviation="EX"/>"#, r#"<FunctionalConstraint abbreviation="EX"/><FunctionalConstraint abbreviation="ST"/><FunctionalConstraint abbreviation="SV"/><FunctionalConstraint abbreviation="CF"/>"#).replace(r#"<BasicType name="VisString255"/>"#, r#"<BasicType name="VisString255"/><BasicType name="BOOLEAN"/><BasicType name="INT32"/>"#);
    let standard_xml = STANDARD.replace(
        "<PresenceCondition name=\"M\"/>",
        "<PresenceCondition name=\"M\"/><PresenceCondition name=\"O\"/><PresenceCondition name=\"MFsubst\"/>",
    );
    let vendor = Document::parse(
        vendor_xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let standard = Document::parse(
        standard_xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&vendor, &standard], [], SetLimits::default(), &mut || {
        Ok(())
    })?;
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="pics-array"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"/><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/></LNodeType><DOType id="Plate" cdc="LPL"><SDO name="sub" type="Sps" count="2"/><DA name="ldNs" fc="EX" bType="VisString255"><Val>Vendor:2020A</Val></DA><DA name="lnNs" fc="EX" bType="VisString255"><Val>Vendor:2020A</Val></DA><DA name="dataNs" fc="EX" bType="VisString255"><Val>Vendor:2020A</Val></DA><DA name="cdcNs" fc="EX" bType="VisString255"><Val>Vendor:2020A</Val></DA></DOType><DOType id="Sps" cdc="SPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType></DataTypeTemplates></SCL>"#;
    let declared = Scl::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
    let ex_type = TypeSpecification::Structure {
        packed: false,
        components: ["ldNs", "lnNs", "dataNs", "cdcNs"]
            .map(|name| TypeComponent {
                name: Some(Cow::Borrowed(name)),
                specification: TypeSpecification::VisibleString(-255),
            })
            .into_iter()
            .collect(),
    };
    let st_type = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some(Cow::Borrowed("sub")),
            specification: TypeSpecification::Array {
                packed: false,
                elements: 2,
                element: Box::new(TypeSpecification::Structure {
                    packed: false,
                    components: vec![TypeComponent {
                        name: Some(Cow::Borrowed("stVal")),
                        specification: TypeSpecification::Boolean,
                    }],
                }),
            },
        }],
    };
    let read = AccessResult::Success(Data::Structure(
        (0..4)
            .map(|_| Data::VisibleString(Cow::Borrowed("Vendor:2020A")))
            .collect(),
    ));
    let fcds = [
        Fcd {
            domain: "ILD",
            logical_node: "GGIO1",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &ex_type,
            read: Some(&read),
        },
        Fcd {
            domain: "ILD",
            logical_node: "GGIO1",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::St,
            specification: &st_type,
            read: None,
        },
    ];
    let mut directory = ng_proto_iec61850::engineering::directory::Stream::new(16, 4096)?;
    let mut checkpoint = || Ok(());
    let mut work = ng_proto_iec61850::engineering::work::Work::new(4096, &mut checkpoint)?;
    directory.accept(
        ng_proto_iec61850::engineering::directory::Page {
            requested_after: None,
            names: &["GGIO1$EX$NamPlt", "GGIO1$ST$NamPlt"],
            more_follows: false,
            continue_after: None,
        },
        &mut work,
    )?;
    directory.finish(&mut work)?;
    let variables = [ng_proto_iec61850::engineering::observation::Variables {
        domain: "ILD",
        stream: &directory,
    }];
    let observed = Model::from_observations(
        Input {
            variable_directories: &variables,
            named_types: &[],
            domains: &["ILD"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        ObservationLimits::default(),
    )?;
    for count in [1, 2] {
        let claims = (0..count)
            .map(|index| ng_proto_iec61850::nsd::profile::Substitution {
                support: ng_proto_iec61850::nsd::profile::Support::Unsupported,
                source: [8; 32],
                locator: if index == 0 { "PICS/sub0" } else { "PICS/sub1" },
                objects: vec![ng_proto_iec61850::nsd::profile::Object {
                    domain: "ILD",
                    logical_node: "GGIO1",
                    path: vec![
                        ng_proto_iec61850::engineering::PathComponent {
                            name: "NamPlt".into(),
                            indices: vec![],
                        },
                        ng_proto_iec61850::engineering::PathComponent {
                            name: "sub".into(),
                            indices: vec![index],
                        },
                    ]
                    .into_boxed_slice(),
                }]
                .into_boxed_slice(),
            })
            .collect::<Vec<_>>();
        let qualified = set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: &claims,
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: Some(Rules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let object = &qualified.declaration().logical_nodes[1].objects[0];
        let concrete = object
            .scopes
            .iter()
            .filter(|scope| {
                matches!(
                    scope.position,
                    ng_proto_iec61850::engineering::namespace::coverage::Position::Instance { .. }
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(concrete.len(), count as usize);
        assert!(concrete.iter().all(|scope| matches!(
            scope.presence,
            Some(ng_proto_iec61850::nsd::presence::Assessment::Satisfied)
        )));
        assert!(object.scopes.iter().any(|scope| matches!(scope.position, ng_proto_iec61850::engineering::namespace::coverage::Position::Template { remaining_instances:Some(remaining) } if remaining == u64::from(2-count))));
        assert!(concrete.iter().all(|scope| scope
            .substitution_locator
            .as_deref()
            .is_some_and(|locator| locator == "PICS/sub0" || locator == "PICS/sub1")));
        assert!(object
            .scopes
            .iter()
            .filter(|scope| scope.path.len() == 2)
            .filter(|scope| matches!(
                scope.position,
                ng_proto_iec61850::engineering::namespace::coverage::Position::Template { .. }
            ))
            .all(|scope| matches!(
                scope.presence,
                Some(ng_proto_iec61850::nsd::presence::Assessment::Indeterminate)
            )));
    }
    for indices in [vec![2], vec![0, 1]] {
        let claims = [ng_proto_iec61850::nsd::profile::Substitution {
            support: ng_proto_iec61850::nsd::profile::Support::Unsupported,
            source: [8; 32],
            locator: "PICS/invalid",
            objects: vec![ng_proto_iec61850::nsd::profile::Object {
                domain: "ILD",
                logical_node: "GGIO1",
                path: vec![
                    ng_proto_iec61850::engineering::PathComponent {
                        name: "NamPlt".into(),
                        indices: vec![],
                    },
                    ng_proto_iec61850::engineering::PathComponent {
                        name: "sub".into(),
                        indices,
                    },
                ]
                .into_boxed_slice(),
            }]
            .into_boxed_slice(),
        }];
        let result = set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: &claims,
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: Some(Rules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1,
            },
            SetLimits::default(),
            &mut || Ok(()),
        );
        assert!(matches!(
            result,
            Err(
                ng_proto_iec61850::nsd::qualification::QualificationError::Namespace(
                    Error::Reference { .. }
                )
            )
        ));
    }
    let claims = [vec![], vec![0]]
        .into_iter()
        .map(|indices| ng_proto_iec61850::nsd::profile::Substitution {
            support: ng_proto_iec61850::nsd::profile::Support::Unsupported,
            source: [8; 32],
            locator: "PICS/overlap",
            objects: vec![ng_proto_iec61850::nsd::profile::Object {
                domain: "ILD",
                logical_node: "GGIO1",
                path: vec![
                    ng_proto_iec61850::engineering::PathComponent {
                        name: "NamPlt".into(),
                        indices: vec![],
                    },
                    ng_proto_iec61850::engineering::PathComponent {
                        name: "sub".into(),
                        indices,
                    },
                ]
                .into_boxed_slice(),
            }]
            .into_boxed_slice(),
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: &claims,
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: Some(Rules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1
            },
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(
            ng_proto_iec61850::nsd::qualification::QualificationError::Namespace(
                Error::Duplicate { .. }
            )
        )
    ));
    Ok(())
}

/// Complete local agreement must never certify private CDC or LN ownership.
#[test]
fn private_cdc_agreement_is_not_standard_owner_qualification() -> TestResult {
    let parse = |xml: &str| {
        Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )
    };
    let vendor = parse(NSD)?;
    let acsi = parse(STANDARD)?;
    let standard = |part: &str| {
        format!(
            r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-{part}" version="2007" revision="B" namespaceType="basic"/>"#
        )
    };
    let cdc = parse(&standard("7-3"))?;
    let ln = parse(&standard("7-4"))?;
    let set = NamespaceSet::resolve(
        [&vendor, &acsi, &cdc, &ln],
        [],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let declared = declaration(false)?;
    let observed = observation("Vendor:2020A", true, -255, None)?;
    let qualified = set.qualify_logical_device(
        DeviceInput {
            mapping: None,
            substitution: &[],
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domain: "ILD",
            rules: Rules::Iec71Edition2,
            actual_rules: Some(Rules::Iec71Edition2),
            presence_rules: RuleSet::Tr9010Edition1,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(qualified.complete());
    let originals = || OwnerOriginals {
        acsi: &acsi,
        data_classes: &cdc,
        logical_nodes: &ln,
        editions: [OwnerEdition::TwoAmended; 3],
    };
    let assessment = set.assess_standard_owners(
        &qualified,
        originals(),
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!assessment.complete());
    assert!(assessment.unresolved());
    assert!(!assessment.extensions().is_empty());
    assert!(assessment
        .conflicts()
        .iter()
        .any(|value| matches!(value, OwnerConflict::CdcOwner(_))));
    assert!(assessment
        .conflicts()
        .iter()
        .any(|value| matches!(value, OwnerConflict::CdcNamespace(_))));
    let mut mismatched = originals();
    mismatched.editions[1] = OwnerEdition::Two;
    assert!(matches!(
        set.assess_standard_owners(&qualified, mismatched, SetLimits::default(), &mut || Ok(())),
        Err(Error::Reference { .. })
    ));
    let foreign_cdc = parse(&standard("7-3"))?;
    let mut foreign = originals();
    foreign.data_classes = &foreign_cdc;
    assert!(matches!(
        set.assess_standard_owners(&qualified, foreign, SetLimits::default(), &mut || Ok(())),
        Err(Error::Reference { .. })
    ));
    let other_set = NamespaceSet::resolve(
        [&vendor, &acsi, &ln, &cdc],
        [],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(matches!(
        other_set.assess_standard_owners(
            &qualified,
            originals(),
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    for limits in [
        SetLimits {
            max_work: assessment.work_used() - 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: assessment.reserved_bytes() - 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.assess_standard_owners(&qualified, originals(), limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut checkpoints = 0;
    set.assess_standard_owners(&qualified, originals(), SetLimits::default(), &mut || {
        checkpoints += 1;
        Ok(())
    })?;
    let mut actual = 0;
    assert!(matches!(
        set.assess_standard_owners(&qualified, originals(), SetLimits::default(), &mut || {
            actual += 1;
            if actual == checkpoints {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    Ok(())
}
/// Actual imported standard CDC ownership is accepted without granting service or edition authority.
#[test]
fn exact_standard_owners_close_without_private_cdc_definitions() -> TestResult {
    let parse = |xml: &str| {
        Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )
    };
    let acsi = parse(&STANDARD.replace("<PresenceConditions>", "<BasicTypes><BasicType name=\"VisString255\"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation=\"EX\"/></FunctionalConstraints><PresenceConditions>"))?;
    let cdc_source = NSD
        .split("<CDCs>")
        .nth(1)
        .ok_or("CDC source missing")?
        .split("</CDCs>")
        .next()
        .ok_or("CDC end missing")?;
    let cdc = parse(&format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-3" version="2007" revision="B" namespaceType="basic"><DependsOn id="IEC 61850-7-2" version="2007" revision="B"/><CDCs>{cdc_source}</CDCs></NS>"#
    ))?;
    let ln_source = NSD
        .split("<LNClasses>")
        .nth(1)
        .ok_or("LN source missing")?
        .split("</LNClasses>")
        .next()
        .ok_or("LN end missing")?;
    let ln = parse(&format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-4" version="2007" revision="B" namespaceType="basic"><DependsOn id="IEC 61850-7-3" version="2007" revision="B"/><LNClasses>{ln_source}</LNClasses></NS>"#
    ))?;
    let set = NamespaceSet::resolve([&acsi, &cdc, &ln], [], SetLimits::default(), &mut || Ok(()))?;
    // Keep independent LN/DATA and CDC namespaces; CDC never inherits the LN original owner.
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="owner"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/></LNodeType><DOType id="Plate" cdc="LPL">{}</DOType></DataTypeTemplates></SCL>"#,
        ["ldNs", "lnNs", "dataNs", "cdcNs"]
            .into_iter()
            .map(|name| format!(
                r#"<DA name="{name}" fc="EX" bType="VisString255"><Val>{}</Val></DA>"#,
                if name == "cdcNs" {
                    "IEC 61850-7-3:2007B"
                } else {
                    "IEC 61850-7-4:2007B"
                }
            ))
            .collect::<String>()
    );
    let declared = Scl::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
    for (cdc_value, complete) in [
        ("IEC 61850-7-3:2007B", true),
        ("IEC 61850-7-4:2007B", false),
    ] {
        let observed = observation_values(
            "IEC 61850-7-4:2007B",
            cdc_value,
            true,
            -255,
            None,
            "GGIO1",
            false,
        )?;
        let qualified = set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: &[],
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: Some(Rules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(qualified.complete(), complete);
        let assessment = set.assess_standard_owners(
            &qualified,
            OwnerOriginals {
                acsi: &acsi,
                data_classes: &cdc,
                logical_nodes: &ln,
                editions: [OwnerEdition::TwoAmended; 3],
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(!assessment
            .conflicts()
            .iter()
            .any(|value| matches!(value, OwnerConflict::CdcOwner(_))));
        assert_eq!(
            assessment
                .conflicts()
                .iter()
                .any(|value| matches!(value, OwnerConflict::ObservedCdcNamespace(_))),
            !complete
        );
        assert_eq!(assessment.complete(), complete);
        assert_eq!(assessment.conflict(), !complete);
    }
    let extension = parse(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="PrivateLN" version="2020" revision="A" namespaceType="private"><DependsOn id="IEC 61850-7-4" version="2007" revision="B"/><LNClasses><LNClass name="ZPVT"><DataObject name="NamPlt" type="LPL"/></LNClass></LNClasses></NS>"#,
    )?;
    let extension_set = NamespaceSet::resolve(
        [&acsi, &cdc, &ln, &extension],
        [],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let private_xml = xml
        .replace("IEC 61850-7-4:2007B", "PrivateLN:2020A")
        .replace("lnClass=\"GGIO\"", "lnClass=\"ZPVT\"");
    let private_model = Scl::parse(private_xml.as_bytes(), SclLimits::default())?.compile()?;
    let private_observed = observation_values(
        "PrivateLN:2020A",
        "IEC 61850-7-3:2007B",
        true,
        -255,
        None,
        "ZPVT1",
        false,
    )?;
    let qualified = extension_set.qualify_logical_device(
        DeviceInput {
            mapping: None,
            substitution: &[],
            declaration: &private_model.servers()[0],
            observation: &private_observed.servers()[0],
            domain: "ILD",
            rules: Rules::Iec71Edition2,
            actual_rules: Some(Rules::Iec71Edition2),
            presence_rules: RuleSet::Tr9010Edition1,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(qualified.complete());
    let extension_assessment = extension_set.assess_standard_owners(
        &qualified,
        OwnerOriginals {
            acsi: &acsi,
            data_classes: &cdc,
            logical_nodes: &ln,
            editions: [OwnerEdition::TwoAmended; 3],
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!extension_assessment.complete());
    assert!(
        !extension_assessment.conflict(),
        "an unqualified private LN must not be classified as a prohibited private CDC"
    );
    assert!(extension_assessment.unresolved());
    assert!(!extension_assessment.extensions().is_empty());
    Ok(())
}
fn declaration(with_parent: bool) -> Result<Model, Box<dyn StdError>> {
    let parent = if with_parent {
        r#"<DO name="GrRef" type="Plate"/>"#
    } else {
        ""
    };
    let da = ["ldNs", "lnNs", "dataNs", "cdcNs"]
        .into_iter()
        .map(|name| {
            format!(
                r#"<DA name="{name}" fc="EX" bType="VisString255"><Val>Vendor:2020A</Val></DA>"#
            )
        })
        .collect::<String>();
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="qualification"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/>{parent}</LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/></LNodeType><DOType id="Plate" cdc="LPL">{da}</DOType></DataTypeTemplates></SCL>"#
    );
    Ok(Scl::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}
fn observation(
    value: &'static str,
    read: bool,
    string_bound: i32,
    extra: Option<TypeComponent<'static>>,
) -> Result<Model, Box<dyn StdError>> {
    observation_values(value, value, read, string_bound, extra, "GGIO1", false)
}

/// Original CDC read values are independent of the LN/DATA namespace.
fn observation_values(
    value: &'static str,
    cdc_value: &'static str,
    read: bool,
    string_bound: i32,
    extra: Option<TypeComponent<'static>>,
    logical_node: &'static str,
    closed_directory: bool,
) -> Result<Model, Box<dyn StdError>> {
    observation_profile(
        value,
        cdc_value,
        read,
        string_bound,
        extra,
        logical_node,
        ObservationProfile {
            closed_directory,
            observed_sv: false,
        },
    )
}

/// Fixture decisions construct raw stream/type inputs, never production completeness authority.
struct ObservationProfile {
    closed_directory: bool,
    observed_sv: bool,
}

/// Actual substitution evidence is carried by original FC types and closed native directories.
fn observation_profile(
    value: &'static str,
    cdc_value: &'static str,
    read: bool,
    string_bound: i32,
    extra: Option<TypeComponent<'static>>,
    logical_node: &'static str,
    profile: ObservationProfile,
) -> Result<Model, Box<dyn StdError>> {
    let ObservationProfile {
        closed_directory,
        observed_sv,
    } = profile;
    let names = ["ldNs", "lnNs", "dataNs", "cdcNs"];
    let specification = TypeSpecification::Structure {
        packed: false,
        components: names
            .iter()
            .map(|name| TypeComponent {
                name: Some(Cow::Borrowed(*name)),
                specification: TypeSpecification::VisibleString(string_bound),
            })
            .chain(extra)
            .collect(),
    };
    let result = AccessResult::Success(Data::Structure(
        names
            .iter()
            .map(|name| {
                Data::VisibleString(Cow::Borrowed(if *name == "cdcNs" {
                    cdc_value
                } else {
                    value
                }))
            })
            .collect(),
    ));
    let mut fcds = ["LLN0", logical_node]
        .map(|logical_node| Fcd {
            domain: "ILD",
            logical_node,
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &specification,
            read: read.then_some(&result),
        })
        .into_iter()
        .collect::<Vec<_>>();
    let sv_type = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some(Cow::Borrowed("subEna")),
            specification: TypeSpecification::Boolean,
        }],
    };
    if observed_sv {
        fcds.push(Fcd {
            domain: "ILD",
            logical_node,
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Sv,
            specification: &sv_type,
            read: None,
        });
    }
    let names = if observed_sv {
        vec!["GGIO1$EX$NamPlt", "GGIO1$SV$NamPlt", "LLN0$EX$NamPlt"]
    } else {
        vec!["GGIO1$EX$NamPlt", "LLN0$EX$NamPlt"]
    };
    let mut directory = ng_proto_iec61850::engineering::directory::Stream::new(32, 4096)?;
    let mut checkpoint = || Ok(());
    let mut work = ng_proto_iec61850::engineering::work::Work::new(4096, &mut checkpoint)?;
    directory.accept(
        ng_proto_iec61850::engineering::directory::Page {
            requested_after: None,
            names: &names,
            more_follows: false,
            continue_after: None,
        },
        &mut work,
    )?;
    directory.finish(&mut work)?;
    let variables = [ng_proto_iec61850::engineering::observation::Variables {
        domain: "ILD",
        stream: &directory,
    }];
    Ok(Model::from_observations(
        Input {
            variable_directories: if closed_directory { &variables } else { &[] },
            named_types: &[],
            domains: &["ILD"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        ObservationLimits::default(),
    )?)
}
#[test]
fn actual_complete_original_relationship_is_distinct_from_missing_or_conflicting_reads(
) -> TestResult {
    let doc = Document::parse(
        NSD.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let standard = Document::parse(
        STANDARD.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc, &standard], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration(false)?;
    for (value, read, complete, conflict, unknown) in [
        ("Vendor:2020A", true, true, false, false),
        ("Vendor:2020A", false, false, false, true),
        ("Other:2020A", true, false, true, true),
    ] {
        let observed = observation(value, read, -255, None)?;
        let result = set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: &[],
                declaration: &declared.servers()[0],
                observation: &observed.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: Some(Rules::Iec71Edition2),
                presence_rules: RuleSet::Tr9010Edition1,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(result.complete(), complete, "value={value}, read={read}");
        assert_eq!(result.conflict(), conflict);
        assert_eq!(result.unresolved(), unknown);
        assert_eq!(result.declaration().logical_nodes.len(), 2);
        assert_eq!(result.observations().len(), 2);
    }
    let observed = observation("Vendor:2020A", true, -255, None)?;
    let short_type = observation("Vendor:2020A", true, -31, None)?;
    let rejected_type = set.qualify_logical_device(
        DeviceInput {
            mapping: None,
            substitution: &[],
            declaration: &declared.servers()[0],
            observation: &short_type.servers()[0],
            domain: "ILD",
            rules: Rules::Iec71Edition2,
            actual_rules: Some(Rules::Iec71Edition2),
            presence_rules: RuleSet::Tr9010Edition1,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        !rejected_type.complete(),
        "an actual VisibleString31 cannot qualify declared VisString255"
    );
    assert!(rejected_type.conflict());
    let no_actual_basis = set.qualify_logical_device(
        DeviceInput {
            mapping: None,
            substitution: &[],
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domain: "ILD",
            rules: Rules::Iec71Edition2,
            actual_rules: None,
            presence_rules: RuleSet::Tr9010Edition1,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!no_actual_basis.complete());
    assert!(no_actual_basis.unresolved());
    Ok(())
}

/// Whole-device qualification may resolve omitted metadata only from complete actual scope facts.
#[test]
fn complete_device_defaults_require_successful_reads_exact_definitions_and_rule_applicability(
) -> TestResult {
    let nsd = NSD
        .replace(
            "<DataAttribute name=\"lnNs\" type=\"VisString255\" fc=\"EX\"/>",
            "",
        )
        .replace(
            "<DataAttribute name=\"dataNs\" type=\"VisString255\" fc=\"EX\"/>",
            "",
        )
        .replace(
            "<DataAttribute name=\"cdcNs\" type=\"VisString255\" fc=\"EX\"/>",
            "",
        );
    let doc = Document::parse(
        nsd.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let standard = Document::parse(
        STANDARD.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc, &standard], [], SetLimits::default(), &mut || Ok(()))?;
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="whole-default"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/>{parent}</LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>Vendor:2020A</Val></DA></DOType></DataTypeTemplates></SCL>"#;
    let declared = Scl::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
    let specification = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("ldNs".into()),
            specification: TypeSpecification::VisibleString(-255),
        }],
    };
    let result = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
        "Vendor:2020A".into(),
    )]));
    for (read, rules, complete) in [
        (true, Some(Rules::Iec71Edition2), true),
        (false, Some(Rules::Iec71Edition2), false),
        (true, None, false),
    ] {
        let fcds = ["LLN0", "GGIO1"].map(|logical_node| Fcd {
            domain: "ILD",
            logical_node,
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &specification,
            read: read.then_some(&result),
        });
        let actual = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &["ILD"],
                named_types: &[],
                data_sets: &[],
                reports: &[],
                fcds: &fcds,
            },
            ObservationLimits::default(),
        )?;
        let qualified = set.qualify_logical_device(
            DeviceInput {
                mapping: None,
                substitution: &[],
                declaration: &declared.servers()[0],
                observation: &actual.servers()[0],
                domain: "ILD",
                rules: Rules::Iec71Edition2,
                actual_rules: rules,
                presence_rules: RuleSet::Tr9010Edition1,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(qualified.complete(), complete);
        assert!(!qualified.conflict());
        if complete {
            assert!(qualified.observations().iter().all(|scope| matches!(scope.cdc, ng_proto_iec61850::nsd::namespace::effective::State::Known(value) if matches!(value.origin, ng_proto_iec61850::nsd::namespace::effective::Origin::Definition { .. }))));
            assert!(qualified
                .observations()
                .iter()
                .all(|scope| scope.actual.cdc.value.is_none()));
        }
    }
    Ok(())
}

#[test]
fn private_mandatory_label_does_not_substitute_a_standard_condition_owner() -> TestResult {
    let private = NSD.replace(
        "<DependsOn id=\"IEC 61850-7-2\" version=\"2007\" revision=\"B\"/>",
        "<PresenceConditions><PresenceCondition name=\"M\"/></PresenceConditions>",
    );
    let doc = Document::parse(
        private.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration(false)?;
    let observed = observation("Vendor:2020A", true, -255, None)?;
    let result = set.qualify_logical_device(
        DeviceInput {
            mapping: None,
            substitution: &[],
            declaration: &declared.servers()[0],
            observation: &observed.servers()[0],
            domain: "ILD",
            rules: Rules::Iec71Edition2,
            actual_rules: Some(Rules::Iec71Edition2),
            presence_rules: RuleSet::Tr9010Edition1,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!result.complete());
    assert!(result.unresolved());
    Ok(())
}
#[test]
fn whole_namespace_qualification_has_one_work_byte_and_final_cancellation_envelope() -> TestResult {
    let doc = Document::parse(
        NSD.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let standard = Document::parse(
        STANDARD.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc, &standard], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration(false)?;
    let observed = observation("Vendor:2020A", true, -255, None)?;
    let input = || DeviceInput {
        mapping: None,
        substitution: &[],
        declaration: &declared.servers()[0],
        observation: &observed.servers()[0],
        domain: "ILD",
        rules: Rules::Iec71Edition2,
        actual_rules: Some(Rules::Iec71Edition2),
        presence_rules: RuleSet::Tr9010Edition1,
    };
    let mut calls = 0;
    let result = set.qualify_logical_device(input(), SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    assert!(result.complete());
    assert!(set
        .qualify_logical_device(
            input(),
            SetLimits {
                max_work: result.work_used - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        )
        .is_err());
    assert!(set
        .qualify_logical_device(
            input(),
            SetLimits {
                max_bytes: result.reserved_bytes - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        )
        .is_err());
    let mut final_calls = 0;
    assert!(set
        .qualify_logical_device(input(), SetLimits::default(), &mut || {
            final_calls += 1;
            if final_calls == calls {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        })
        .is_err());
    Ok(())
}

/// Complete FCD closure is independent of namespace values and selected data-set membership.
#[test]
fn complete_fcd_relationship_keeps_missing_extra_and_unselected_sibling_conflicts() -> TestResult {
    use ng_proto_iec61850::engineering::{comparison::Status, type_qualification::Assessment};
    use ng_proto_iec61850::error::ProtocolError;
    let declared = declaration(false)?;
    let device = &declared.servers()[0].logical_devices[0];
    let expected = observation("Vendor:2020A", true, -255, None)?;
    let limits = ng_proto_iec61850::mms::model::Limits {
        max_depth: 64,
        max_array_elements: u32::MAX,
        max_bytes: 1024 * 1024,
    };
    let mut calls = 0;
    let result = Assessment::compile(
        device,
        &expected.servers()[0],
        None,
        limits,
        100_000,
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    assert_eq!(result.scopes.len(), 2);
    assert!(result
        .scopes
        .iter()
        .all(|scope| scope.relationship.status == Status::Agreement));
    for (bytes, work) in [
        (result.reserved_bytes - 1, 100_000),
        (limits.max_bytes, result.work_used - 1),
    ] {
        assert!(matches!(
            Assessment::compile(
                device,
                &expected.servers()[0],
                None,
                ng_proto_iec61850::mms::model::Limits {
                    max_bytes: bytes,
                    ..limits
                },
                work,
                &mut || Ok(())
            ),
            Err(ProtocolError::LimitExceeded { .. })
        ));
    }
    let mut interrupted = 0;
    assert!(matches!(
        Assessment::compile(
            device,
            &expected.servers()[0],
            None,
            limits,
            100_000,
            &mut || {
                interrupted += 1;
                if interrupted == calls {
                    Err(ProtocolError::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(ProtocolError::Cancelled)
    ));
    let wrong = observation("Vendor:2020A", true, -31, None)?;
    let result = Assessment::compile(
        device,
        &wrong.servers()[0],
        None,
        limits,
        100_000,
        &mut || Ok(()),
    )?;
    assert!(result
        .scopes
        .iter()
        .all(|scope| scope.relationship.status == Status::Conflict));
    let sibling = observation(
        "Vendor:2020A",
        false,
        -255,
        Some(TypeComponent {
            name: Some("unselected".into()),
            specification: TypeSpecification::Boolean,
        }),
    )?;
    let result = Assessment::compile(
        device,
        &sibling.servers()[0],
        None,
        limits,
        100_000,
        &mut || Ok(()),
    )?;
    assert!(result
        .scopes
        .iter()
        .all(|scope| scope.relationship.status == Status::Conflict));
    let missing = Model::from_observations(
        Input {
            variable_directories: &[],
            domains: &["ILD"],
            named_types: &[],
            fcds: &[],
            data_sets: &[],
            reports: &[],
        },
        ObservationLimits::default(),
    )?;
    let result = Assessment::compile(
        device,
        &missing.servers()[0],
        None,
        limits,
        100_000,
        &mut || Ok(()),
    )?;
    assert!(result
        .scopes
        .iter()
        .all(|scope| scope.relationship.status == Status::DeclaredOnly));
    let specification = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("unexpected".into()),
            specification: TypeSpecification::Boolean,
        }],
    };
    let actual = Model::from_observations(
        Input {
            variable_directories: &[],
            domains: &["ILD"],
            named_types: &[],
            data_sets: &[],
            reports: &[],
            fcds: &[Fcd {
                domain: "ILD",
                logical_node: "GGIO1",
                object: "Aux",
                functional_constraint: FunctionalConstraint::St,
                specification: &specification,
                read: None,
            }],
        },
        ObservationLimits::default(),
    )?;
    let result = Assessment::compile(
        device,
        &actual.servers()[0],
        None,
        limits,
        100_000,
        &mut || Ok(()),
    )?;
    assert_eq!(result.scopes.len(), 3);
    assert!(result
        .scopes
        .iter()
        .any(|scope| scope.object == "Aux" && scope.relationship.status == Status::ObservedOnly));
    Ok(())
}
