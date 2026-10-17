//! Complete actual LN input joins namespace pins, original members and CDC trees without subsets.

use ng_proto_iec61850::{
    engineering::{
        directory::{Page, Stream},
        namespace::coverage::{Limits as NamespaceLimits, Selection},
        observation::{Fcd, Input, Limits as ObservationLimits, Variables},
        work::Work,
        FunctionalConstraint, Model,
    },
    mms::{
        codec::{TypeComponent, TypeSpecification},
        data::{AccessResult, Data},
    },
    nsd::{
        namespace::Rules,
        presence::RuleSet,
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Limits, Role,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::{borrow::Cow, error::Error as StdError};

const ORIGINAL: &str = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B"><Copyright><Notice>Synthetic whole LN</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/><BasicType name="VisString255"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/><FunctionalConstraint abbreviation="EX"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC><CDC name="LPL"><DataAttribute name="ldNs" type="VisString255" fc="EX"/></CDC></CDCs><LNClasses><LNClass name="GGIO"><DataObject name="NamPlt" type="LPL"/><DataObject name="Ind" type="SPS"/></LNClass></LNClasses></NS>"#;

/// The original includes the actual class/CDC rules and stable namespace metadata vocabulary.
fn original() -> Result<Document, Error> {
    Document::parse(
        ORIGINAL.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

const CONTROL_ORIGINAL: &str = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B">
      <BasicTypes><BasicType name="BOOLEAN"/><BasicType name="VisString255"/></BasicTypes>
      <FunctionalConstraints><FunctionalConstraint abbreviation="CF"/><FunctionalConstraint abbreviation="ST"/><FunctionalConstraint abbreviation="EX"/></FunctionalConstraints>
      <PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="MFsbo"/><PresenceCondition name="MFenhanced"/></PresenceConditions>
      <Enumerations><Enumeration name="CtlModelKind"><Literal name="status-only" literalVal="0"/><Literal name="direct-with-normal-security" literalVal="1"/><Literal name="sbo-with-normal-security" literalVal="2"/><Literal name="direct-with-enhanced-security" literalVal="3"/><Literal name="sbo-with-enhanced-security" literalVal="4"/></Enumeration></Enumerations>
      <CDCs><CDC name="LPL"><DataAttribute name="ldNs" type="VisString255" fc="EX"/></CDC><CDC name="ENC"><DataAttribute name="ctlModel" type="CtlModelKind" typeKind="ENUMERATED" fc="CF" presCond="M"/><DataAttribute name="selected" type="BOOLEAN" fc="ST" presCond="MFsbo"/><DataAttribute name="terminated" type="BOOLEAN" fc="ST" presCond="MFenhanced"/></CDC></CDCs>
      <LNClasses><LNClass name="GGIO"><DataObject name="NamPlt" type="LPL"/><DataObject name="Ind" type="ENC"/></LNClass></LNClasses>
    </NS>"#;

const INDEXED_CONTROL_SCL: &str = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="indexed-control"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"><DOI name="Ind"><SDI name="sub" ix="0"><DAI name="ctlModel"><Val>direct-with-normal-security</Val></DAI></SDI><SDI name="sub" ix="1"><DAI name="ctlModel"><Val>status-only</Val></DAI></SDI></DOI></LN></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Container"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA></DOType><DOType id="Container" cdc="ROOT"><DA name="width" fc="CF" bType="INT32"><Val>2</Val></DA><SDO name="sub" type="Control" count="2"/></DOType><DOType id="Control" cdc="ENC"><DA name="ctlModel" fc="CF" bType="Enum" type="LocalControl"><Val>status-only</Val></DA></DOType><EnumType id="LocalControl"><EnumVal ord="0">status-only</EnumVal><EnumVal ord="1">direct-with-normal-security</EnumVal><EnumVal ord="2">sbo-with-normal-security</EnumVal><EnumVal ord="3">direct-with-enhanced-security</EnumVal><EnumVal ord="4">sbo-with-enhanced-security</EnumVal></EnumType></DataTypeTemplates></SCL>"#;

/// Complete CF native shape and raw read own independent EX namespaces and directory closure.
fn control_observation(
    control_type: TypeSpecification<'_>,
    control: Option<AccessResult<'_>>,
    closed: bool,
) -> Result<Model, Box<dyn StdError>> {
    let namespace_type = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("ldNs".into()),
            specification: TypeSpecification::VisibleString(-255),
        }],
    };
    let namespace = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
        Cow::Borrowed("IEC 61850-7-2:2007B"),
    )]));
    let fcds = [
        Fcd {
            domain: "IEDLD",
            logical_node: "LLN0",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &namespace_type,
            read: Some(&namespace),
        },
        Fcd {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &namespace_type,
            read: Some(&namespace),
        },
        Fcd {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::Cf,
            specification: &control_type,
            read: control.as_ref(),
        },
    ];
    let names = ["GGIO1$CF$Ind", "GGIO1$EX$NamPlt", "LLN0$EX$NamPlt"];
    let mut directory = Stream::new(16, 4096)?;
    let mut checkpoint = || Ok(());
    let mut work = Work::new(4096, &mut checkpoint)?;
    directory.accept(
        Page {
            requested_after: None,
            names: &names,
            more_follows: false,
            continue_after: None,
        },
        &mut work,
    )?;
    directory.finish(&mut work)?;
    let variables = [Variables {
        domain: "IEDLD",
        stream: &directory,
    }];
    Ok(Model::from_observations(
        Input {
            variable_directories: if closed { &variables } else { &[] },
            named_types: &[],
            domains: &["IEDLD"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        ObservationLimits::default(),
    )?)
}

/// Exact original enum values, rather than local type IDs, own declared control predicates.
#[test]
fn exact_indexed_control_context_never_borrows_another_array_element(
) -> Result<(), Box<dyn StdError>> {
    let source=CONTROL_ORIGINAL.replace("<CDC name=\"ENC\">", "<CDC name=\"ROOT\"><SubDataObject name=\"sub\" type=\"ENC\" isArray=\"true\" sizeAttribute=\"width\"/><DataAttribute name=\"width\" type=\"INT32\" fc=\"CF\"/></CDC><CDC name=\"ENC\">").replace("<BasicType name=\"BOOLEAN\"/>","<BasicType name=\"BOOLEAN\"/><BasicType name=\"INT32\"/>").replace("<DataObject name=\"Ind\" type=\"ENC\"/>","<DataObject name=\"Ind\" type=\"ROOT\"/>");
    let doc = Document::parse(
        source.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model =
        SclDocument::parse(INDEXED_CONTROL_SCL.as_bytes(), SclLimits::default())?.compile()?;
    let server = &model.servers()[0];
    let device = &server.logical_devices[0];
    let namespaces = device
        .logical_nodes
        .iter()
        .map(|node| {
            node.objects
                .iter()
                .map(|object| {
                    server.namespace_coverage(
                        Selection {
                            domain: "IEDLD",
                            logical_node: &node.name,
                            object: &object.name,
                        },
                        &[],
                        NamespaceLimits::default(),
                        &mut || Ok(()),
                    )
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        namespaces[1][1].entries().len(),
        4,
        "root, template and both exact ctlModel overrides must be retained"
    );
    for (ordinals, conflicts) in [
        ([1, 0], [false, false]),
        ([0, 1], [true, true]),
        ([1, 4], [false, true]),
    ] {
        let control_type = TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some("sub".into()),
                specification: TypeSpecification::Array {
                    packed: false,
                    elements: 2,
                    element: Box::new(TypeSpecification::Structure {
                        packed: false,
                        components: vec![TypeComponent {
                            name: Some("ctlModel".into()),
                            specification: TypeSpecification::Integer(8),
                        }],
                    }),
                },
            }],
        };
        let control = AccessResult::Success(Data::Structure(vec![Data::Array(
            ordinals
                .map(|value| Data::Structure(vec![Data::Integer(value)]))
                .into(),
        )]));
        let observed = control_observation(control_type, Some(control), true)?;
        let result = set.assess_logical_device(
            device,
            &namespaces,
            ng_proto_iec61850::nsd::logical_node::DeviceContext {
                namespace_rules: Rules::Iec71Edition2,
                presence_rules: RuleSet::Tr9010Edition1,
                profile: Some(ng_proto_iec61850::nsd::profile::Context {
                    mapping: Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
                    declaration_server: server,
                    observation_server: &observed.servers()[0],
                    observation: observed.servers()[0].device("IEDLD").ok_or("domain")?,
                    substitution: &[],
                }),
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let scopes = &result.logical_nodes[1].objects[1].scopes;
        assert_eq!(scopes.len(), 4);
        for (scope, expected) in scopes[2..].iter().zip(conflicts) {
            assert_eq!(scope.control_model.conflict(), expected);
            assert!(!scope.control_model.unresolved());
        }
        assert!(matches!(
            scopes[1].position,
            ng_proto_iec61850::engineering::namespace::coverage::Position::Template {
                remaining_instances: Some(0)
            }
        ));
        assert!(
            scopes[1].control_model.unresolved(),
            "an unused template must never select array element zero"
        );
        let observation = observed.servers()[0].device("IEDLD").ok_or("domain")?;
        let context = || ng_proto_iec61850::nsd::logical_node::DeviceContext {
            namespace_rules: Rules::Iec71Edition2,
            presence_rules: RuleSet::Tr9010Edition1,
            profile: Some(ng_proto_iec61850::nsd::profile::Context {
                mapping: Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
                declaration_server: server,
                observation_server: &observed.servers()[0],
                observation,
                substitution: &[],
            }),
        };
        let mut count = 0;
        set.assess_logical_device(
            device,
            &namespaces,
            context(),
            SetLimits::default(),
            &mut || {
                count += 1;
                Ok(())
            },
        )?;
        let mut current = 0;
        assert!(matches!(
            set.assess_logical_device(
                device,
                &namespaces,
                context(),
                SetLimits::default(),
                &mut || {
                    current += 1;
                    if current == count {
                        Err(Error::Cancelled)
                    } else {
                        Ok(())
                    }
                }
            ),
            Err(Error::Cancelled)
        ));
        for limits in [
            SetLimits {
                max_work: 1,
                ..SetLimits::default()
            },
            SetLimits {
                max_bytes: 1,
                ..SetLimits::default()
            },
        ] {
            assert!(matches!(
                set.assess_logical_device(device, &namespaces, context(), limits, &mut || Ok(())),
                Err(Error::Capacity { .. })
            ));
        }
    }
    Ok(())
}

/// Exact original enum values, rather than local type IDs, own declared control predicates.
#[test]
fn nested_control_axes_preserve_partial_templates_and_exact_native_structure_order(
) -> Result<(), Box<dyn StdError>> {
    let source=CONTROL_ORIGINAL.replace("<CDC name=\"ENC\">", "<CDC name=\"ROOT\"><SubDataObject name=\"outer\" type=\"MIDDLE\" isArray=\"true\" sizeAttribute=\"width\"/><DataAttribute name=\"width\" type=\"INT32\" fc=\"CF\"/></CDC><CDC name=\"MIDDLE\"><SubDataObject name=\"inner\" type=\"ENC\" isArray=\"true\" sizeAttribute=\"width\"/><DataAttribute name=\"width\" type=\"INT32\" fc=\"CF\"/></CDC><CDC name=\"ENC\">").replace("<BasicType name=\"BOOLEAN\"/>","<BasicType name=\"BOOLEAN\"/><BasicType name=\"INT32\"/>").replace("<DataObject name=\"Ind\" type=\"ENC\"/>","<DataObject name=\"Ind\" type=\"ROOT\"/>");
    let doc = Document::parse(
        source.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let xml=INDEXED_CONTROL_SCL.replace("<SDI name=\"sub\" ix=\"0\"><DAI", "<SDI name=\"outer\" ix=\"1\"><SDI name=\"inner\" ix=\"0\"><DAI").replace("</DAI></SDI><SDI name=\"sub\" ix=\"1\">", "</DAI></SDI><SDI name=\"inner\" ix=\"1\">").replace("</DAI></SDI></DOI>","</DAI></SDI></SDI></DOI>").replace("<SDO name=\"sub\" type=\"Control\" count=\"2\"/>","<SDO name=\"outer\" type=\"Middle\" count=\"2\"/>").replace("<DOType id=\"Control\" cdc=\"ENC\">","<DOType id=\"Middle\" cdc=\"MIDDLE\"><DA name=\"width\" fc=\"CF\" bType=\"INT32\"><Val>2</Val></DA><SDO name=\"inner\" type=\"Control\" count=\"2\"/></DOType><DOType id=\"Control\" cdc=\"ENC\">");
    let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
    let server = &model.servers()[0];
    let device = &server.logical_devices[0];
    let namespaces = device
        .logical_nodes
        .iter()
        .map(|node| {
            node.objects
                .iter()
                .map(|object| {
                    server.namespace_coverage(
                        Selection {
                            domain: "IEDLD",
                            logical_node: &node.name,
                            object: &object.name,
                        },
                        &[],
                        NamespaceLimits::default(),
                        &mut || Ok(()),
                    )
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(namespaces[1][1].entries().len(), 5);
    for (row, outer_count, expected) in [
        ([1, 0], 2, [false, false]),
        ([0, 1], 2, [true, true]),
        ([1, 4], 2, [false, true]),
        ([1, 0], 3, [true, true]),
    ] {
        let leaf = TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some("ctlModel".into()),
                specification: TypeSpecification::Integer(8),
            }],
        };
        let middle = TypeSpecification::Structure {
            packed: false,
            components: vec![
                TypeComponent {
                    name: Some("inner".into()),
                    specification: TypeSpecification::Array {
                        packed: false,
                        elements: 2,
                        element: Box::new(leaf),
                    },
                },
                TypeComponent {
                    name: Some("width".into()),
                    specification: TypeSpecification::Integer(32),
                },
            ],
        };
        let root = TypeSpecification::Structure {
            packed: false,
            components: vec![
                TypeComponent {
                    name: Some("outer".into()),
                    specification: TypeSpecification::Array {
                        packed: false,
                        elements: outer_count,
                        element: Box::new(middle),
                    },
                },
                TypeComponent {
                    name: Some("width".into()),
                    specification: TypeSpecification::Integer(32),
                },
            ],
        };
        let values = [[4, 4], row, [4, 4]][..outer_count as usize]
            .iter()
            .map(|row| {
                Data::Structure(vec![
                    Data::Array(
                        row.map(|ordinal| Data::Structure(vec![Data::Integer(ordinal)]))
                            .into(),
                    ),
                    Data::Integer(2),
                ])
            })
            .collect::<Vec<_>>();
        let observed = control_observation(
            root,
            Some(AccessResult::Success(Data::Structure(vec![
                Data::Array(values),
                Data::Integer(2),
            ]))),
            true,
        )?;
        let result = set.assess_logical_device(
            device,
            &namespaces,
            ng_proto_iec61850::nsd::logical_node::DeviceContext {
                namespace_rules: Rules::Iec71Edition2,
                presence_rules: RuleSet::Tr9010Edition1,
                profile: Some(ng_proto_iec61850::nsd::profile::Context {
                    mapping: Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
                    declaration_server: server,
                    observation_server: &observed.servers()[0],
                    observation: observed.servers()[0].device("IEDLD").ok_or("domain")?,
                    substitution: &[],
                }),
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let scopes = &result.logical_nodes[1].objects[1].scopes;
        assert_eq!(scopes.len(), 5);
        assert!(matches!(
            scopes[2].position,
            ng_proto_iec61850::engineering::namespace::coverage::Position::Template {
                remaining_instances: Some(2)
            }
        ));
        assert!(
            scopes[2].control_model.unresolved(),
            "uncovered row cannot use values from a selected row"
        );
        for (scope, conflict) in scopes[3..].iter().zip(expected) {
            assert_eq!(scope.control_model.conflict(), conflict);
            assert!(!scope.control_model.unresolved());
            assert!(
                matches!(scope.position,ng_proto_iec61850::engineering::namespace::coverage::Position::Instance {path,bounds_known:true} if path[1].indices==[1])
            );
        }
    }
    Ok(())
}

/// Exact original enum values, rather than local type IDs, own declared control predicates.
#[test]
fn complete_control_context_resolves_sbo_and_enhanced_without_caller_predicates(
) -> Result<(), Box<dyn StdError>> {
    let doc = Document::parse(
        CONTROL_ORIGINAL.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    for (value, selected, terminated, expected) in [
        ("status-only", false, false, true),
        ("direct-with-normal-security", false, false, true),
        ("sbo-with-normal-security", true, false, true),
        ("direct-with-enhanced-security", false, true, true),
        ("sbo-with-enhanced-security", true, true, true),
        ("", false, false, false),
        ("sbo-with-normal-security", false, false, false),
        ("direct-with-enhanced-security", false, false, false),
        ("status-only", true, false, false),
    ] {
        let fields = format!(
            r#"<DA name="ctlModel" fc="CF" bType="Enum" type="LocalControl"><Val>{value}</Val></DA>{}{}"#,
            if selected {
                r#"<DA name="selected" fc="ST" bType="BOOLEAN"/>"#
            } else {
                ""
            },
            if terminated {
                r#"<DA name="terminated" fc="ST" bType="BOOLEAN"/>"#
            } else {
                ""
            }
        );
        let mut xml = format!(
            r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="control-profile"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Control"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA></DOType><DOType id="Control" cdc="ENC">{fields}</DOType><EnumType id="LocalControl"><EnumVal ord="0">status-only</EnumVal><EnumVal ord="1">direct-with-normal-security</EnumVal><EnumVal ord="2">sbo-with-normal-security</EnumVal><EnumVal ord="3">direct-with-enhanced-security</EnumVal><EnumVal ord="4">sbo-with-enhanced-security</EnumVal></EnumType></DataTypeTemplates></SCL>"#
        );
        if value.is_empty() {
            xml = xml.replace("<Val></Val>", "");
        }
        let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
        let server = &model.servers()[0];
        let node = server.logical_devices[0]
            .node("GGIO1")
            .ok_or("control node")?;
        let inputs = node
            .objects
            .iter()
            .map(|object| {
                server.namespace_coverage(
                    Selection {
                        domain: "IEDLD",
                        logical_node: "GGIO1",
                        object: &object.name,
                    },
                    &[],
                    NamespaceLimits::default(),
                    &mut || Ok(()),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let result = set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(
            !result.conflict && !result.unresolved,
            expected,
            "{value}, selected={selected}, terminated={terminated}"
        );
        if value == "status-only" && !selected {
            let device = &server.logical_devices[0];
            let namespaces = device
                .logical_nodes
                .iter()
                .map(|node| {
                    node.objects
                        .iter()
                        .map(|object| {
                            server.namespace_coverage(
                                Selection {
                                    domain: "IEDLD",
                                    logical_node: &node.name,
                                    object: &object.name,
                                },
                                &[],
                                NamespaceLimits::default(),
                                &mut || Ok(()),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?;
            for (actual, failure, closed, width, mapped, conflict, unknown) in [
                (Some(0), false, true, 32, true, false, false),
                (Some(0), false, true, 8, true, false, false),
                (Some(0), false, true, 4, true, false, false),
                (Some(0), false, true, 3, true, true, false),
                (Some(0), false, true, 32, false, false, true),
                (Some(4), false, true, 32, true, true, false),
                (Some(5), false, true, 32, true, true, false),
                (None, false, true, 32, true, false, true),
                (None, true, true, 32, true, false, true),
                (Some(0), false, false, 32, true, false, true),
            ] {
                let control_type = TypeSpecification::Structure {
                    packed: false,
                    components: vec![TypeComponent {
                        name: Some("ctlModel".into()),
                        specification: TypeSpecification::Integer(width),
                    }],
                };
                let control = if failure {
                    Some(AccessResult::Failure(3.into()))
                } else {
                    actual.map(|value| {
                        AccessResult::Success(Data::Structure(vec![Data::Integer(value)]))
                    })
                };
                let observed = control_observation(control_type, control, closed)?;
                let result = set.assess_logical_device(
                    device,
                    &namespaces,
                    ng_proto_iec61850::nsd::logical_node::DeviceContext {
                        namespace_rules: Rules::Iec71Edition2,
                        presence_rules: RuleSet::Tr9010Edition1,
                        profile: Some(ng_proto_iec61850::nsd::profile::Context {
                            mapping: mapped.then_some(
                                ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2,
                            ),
                            declaration_server: server,
                            observation_server: &observed.servers()[0],
                            observation: observed.servers()[0]
                                .device("IEDLD")
                                .ok_or("actual domain")?,
                            substitution: &[],
                        }),
                    },
                    SetLimits::default(),
                    &mut || Ok(()),
                )?;
                let scope = &result.logical_nodes[1].objects[1].scopes[0];
                assert_eq!(scope.control_model.conflict(), conflict);
                assert_eq!(scope.control_model.unresolved(), unknown);
                assert_eq!(scope.conflict, conflict);
                assert_eq!(scope.unresolved, unknown);
                assert!(
                    matches!(
                        scope.presence,
                        Some(ng_proto_iec61850::nsd::presence::Assessment::Satisfied)
                    ),
                    "declared presence must remain independent of captured value"
                );
            }
            assert!(SclDocument::parse(
                xml.replace("<Val>status-only</Val>", "<Val>0</Val>")
                    .as_bytes(),
                SclLimits::default()
            )?
            .compile()
            .is_err());
            for change in [
                xml.replace("<Val>status-only</Val>", "<Val sGroup=\"1\">status-only</Val>"),
                xml.replace("<EnumVal ord=\"0\">status-only</EnumVal>", "<EnumVal ord=\"0\">forged-status</EnumVal>").replace("<Val>status-only</Val>", "<Val>forged-status</Val>"),
                xml.replace("<LN lnClass=\"GGIO\" inst=\"1\" lnType=\"Gio\"/>", "<LN lnClass=\"GGIO\" inst=\"1\" lnType=\"Gio\"><DOI name=\"Ind\"><DAI name=\"ctlModel\"><Val>sbo-with-normal-security</Val></DAI></DOI></LN>"),
            ] {
                let changed = SclDocument::parse(change.as_bytes(), SclLimits::default())?.compile()?;
                let server = &changed.servers()[0];
                let node = server.logical_devices[0].node("GGIO1").ok_or("changed control node")?;
                let inputs = node.objects.iter().map(|object|server.namespace_coverage(
                    Selection { domain:"IEDLD",logical_node:"GGIO1",object:&object.name }, &[], NamespaceLimits::default(), &mut || Ok(()),
                )).collect::<Result<Vec<_>,_>>()?;
                let changed = set.assess_logical_node(node,&inputs,Rules::Iec71Edition2,RuleSet::Tr9010Edition1,SetLimits::default(),&mut ||Ok(()))?;
                assert!(changed.conflict || changed.unresolved);
            }
            for limits in [
                SetLimits {
                    max_work: 1,
                    ..SetLimits::default()
                },
                SetLimits {
                    max_bytes: 1,
                    ..SetLimits::default()
                },
            ] {
                assert!(matches!(
                    set.assess_logical_node(
                        node,
                        &inputs,
                        Rules::Iec71Edition2,
                        RuleSet::Tr9010Edition1,
                        limits,
                        &mut || Ok(())
                    ),
                    Err(Error::Capacity { .. })
                ));
            }
            let mut count = 0;
            set.assess_logical_node(
                node,
                &inputs,
                Rules::Iec71Edition2,
                RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || {
                    count += 1;
                    Ok(())
                },
            )?;
            let mut current = 0;
            assert!(matches!(
                set.assess_logical_node(
                    node,
                    &inputs,
                    Rules::Iec71Edition2,
                    RuleSet::Tr9010Edition1,
                    SetLimits::default(),
                    &mut || {
                        current += 1;
                        if current == count {
                            Err(Error::Cancelled)
                        } else {
                            Ok(())
                        }
                    }
                ),
                Err(Error::Cancelled)
            ));
        }
    }
    Ok(())
}

/// Complete actual LN context must resolve standard CDC attribute predicates internally.
#[test]
fn amended_control_context_uses_declared_model_and_optional_inactive_fields(
) -> Result<(), Box<dyn StdError>> {
    let source = CONTROL_ORIGINAL
        .replace("MFsbo", "MOsbo")
        .replace("MFenhanced", "MOenhanced");
    let original = Document::parse(
        source.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    for (model_name, requires_selected, requires_termination) in [
        ("status-only", false, false),
        ("direct-with-normal-security", false, false),
        ("sbo-with-normal-security", true, false),
        ("direct-with-enhanced-security", false, true),
        ("sbo-with-enhanced-security", true, true),
    ] {
        for (selected, terminated) in [(false, false), (true, false), (false, true), (true, true)] {
            let fields = format!(
                r#"<DA name="ctlModel" fc="CF" bType="Enum" type="LocalControl"><Val>{model_name}</Val></DA>{}{}"#,
                if selected {
                    r#"<DA name="selected" fc="ST" bType="BOOLEAN"/>"#
                } else {
                    ""
                },
                if terminated {
                    r#"<DA name="terminated" fc="ST" bType="BOOLEAN"/>"#
                } else {
                    ""
                }
            );
            let xml = format!(
                r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="amended-control"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Control"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA></DOType><DOType id="Control" cdc="ENC">{fields}</DOType><EnumType id="LocalControl"><EnumVal ord="0">status-only</EnumVal><EnumVal ord="1">direct-with-normal-security</EnumVal><EnumVal ord="2">sbo-with-normal-security</EnumVal><EnumVal ord="3">direct-with-enhanced-security</EnumVal><EnumVal ord="4">sbo-with-enhanced-security</EnumVal></EnumType></DataTypeTemplates></SCL>"#
            );
            let declaration =
                SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
            let server = &declaration.servers()[0];
            let node = server.logical_devices[0]
                .node("GGIO1")
                .ok_or("control LN")?;
            let inputs = node
                .objects
                .iter()
                .map(|object| {
                    server.namespace_coverage(
                        Selection {
                            domain: "IEDLD",
                            logical_node: "GGIO1",
                            object: &object.name,
                        },
                        &[],
                        NamespaceLimits::default(),
                        &mut || Ok(()),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let result = set.assess_logical_node(
                node,
                &inputs,
                Rules::Iec71Edition2,
                RuleSet::Iec71Amendment2020,
                SetLimits::default(),
                &mut || Ok(()),
            )?;
            assert!(
                !result.unresolved,
                "{model_name}: control predicate must be derived internally"
            );
            assert_eq!(
                result.conflict,
                (requires_selected && !selected) || (requires_termination && !terminated),
                "{model_name}, selected={selected}, terminated={terminated}"
            );
        }
    }
    Ok(())
}

/// Complete actual LN context must resolve standard CDC attribute predicates internally.
#[test]
fn complete_ln_context_resolves_cdc_moln0_without_a_caller_predicate(
) -> Result<(), Box<dyn StdError>> {
    let source = ORIGINAL
        .replace(
            "<PresenceCondition name=\"O\"/>",
            "<PresenceCondition name=\"O\"/><PresenceCondition name=\"MOln0\"/>",
        )
        .replace(
            "name=\"ldNs\" type=\"VisString255\" fc=\"EX\"/>",
            "name=\"ldNs\" type=\"VisString255\" fc=\"EX\" presCond=\"MOln0\"/>",
        );
    let doc = Document::parse(
        source.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration("IEC 61850-7-2:2007B", "BOOLEAN")?;
    let server = &model.servers()[0];
    let node = server.logical_devices[0]
        .node("GGIO1")
        .ok_or("complete LN")?;
    let mut inputs = Vec::new();
    for object in &node.objects {
        inputs.push(server.namespace_coverage(
            Selection {
                domain: "IEDLD",
                logical_node: "GGIO1",
                object: &object.name,
            },
            &[],
            NamespaceLimits::default(),
            &mut || Ok(()),
        )?);
    }
    let result = set.assess_logical_node(
        node,
        &inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!result.conflict);
    assert!(
        !result.unresolved,
        "complete non-LLN0 context must establish optional MOln0 attributes"
    );
    Ok(())
}

/// Missing original namespace authority cannot satisfy contextual namespace predicates.
#[test]
fn complete_cdc_namespace_context_requires_exact_pinned_owners() -> Result<(), Box<dyn StdError>> {
    let source = ORIGINAL
        .replace(
            "<PresenceCondition name=\"O\"/>",
            "<PresenceCondition name=\"O\"/><PresenceCondition name=\"MOlnNs\"/>",
        )
        .replace(
            "<CDC name=\"LPL\">",
            "<CDC name=\"LPL\"><DataAttribute name=\"lnNs\" type=\"VisString255\" fc=\"EX\" presCond=\"MOlnNs\"/>",
        );
    let doc = Document::parse(
        source.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    for (base, unresolved) in [("IEC 61850-7-2:2007B", false), ("Missing:2007B", true)] {
        let model = declaration(base, "BOOLEAN")?;
        let server = &model.servers()[0];
        let node = server.logical_devices[0]
            .node("GGIO1")
            .ok_or("complete LN")?;
        let mut inputs = Vec::new();
        for object in &node.objects {
            inputs.push(server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )?);
        }
        let result = set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(!result.conflict);
        assert_eq!(result.unresolved, unresolved);
    }
    Ok(())
}

/// A different LN namespace is assessed from its exact lnNs declaration and admitted original.
#[test]
fn different_ln_namespace_owner_requires_the_scoped_attribute() -> Result<(), Box<dyn StdError>> {
    let xml = ORIGINAL.replace("</PresenceConditions>", r#"<PresenceCondition name="MOlnNs"/></PresenceConditions>"#)
        .replace(r#"<CDC name="LPL">"#, r#"<CDC name="LPL"><DataAttribute name="lnNs" type="VisString255" fc="EX" presCond="MOlnNs"/>"#);
    let original = Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let extension = Document::parse(br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Extended" version="2020" revision="A" namespaceType="private"><DependsOn id="IEC 61850-7-2" version="2007" revision="B"/></NS>"#, Role::Data, Limits::default(), &mut || Ok(()))?;
    let set = NamespaceSet::resolve(
        [&original, &extension],
        [],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for (value, unresolved) in [("Extended:2020A", false), ("Missing:2020A", true)] {
        let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="ln-context"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="LnPlate"/><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA></DOType><DOType id="LnPlate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA><DA name="lnNs" fc="EX" bType="VisString255"><Val>CONTEXT</Val></DA></DOType><DOType id="Sps" cdc="SPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType></DataTypeTemplates></SCL>"#.replace("CONTEXT", value);
        let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
        let server = &model.servers()[0];
        let node = server.logical_devices[0].node("GGIO1").ok_or("LN")?;
        let inputs = node
            .objects
            .iter()
            .map(|object| {
                server.namespace_coverage(
                    Selection {
                        domain: "IEDLD",
                        logical_node: "GGIO1",
                        object: &object.name,
                    },
                    &[],
                    NamespaceLimits::default(),
                    &mut || Ok(()),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let result = set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(!result.conflict);
        assert_eq!(result.unresolved, unresolved);
    }
    Ok(())
}

/// Fully overridden SDO templates retain unknown evidence without poisoning concrete qualification.
#[test]
fn concrete_sdo_namespace_conditions_use_each_override_and_exact_import_owner(
) -> Result<(), Box<dyn StdError>> {
    use ng_proto_iec61850::{
        engineering::namespace::coverage::Position, nsd::presence::Assessment,
    };
    let xml = ORIGINAL
        .replace("</BasicTypes>", r#"<BasicType name="INT32"/></BasicTypes>"#)
        .replace("</FunctionalConstraints>", r#"<FunctionalConstraint abbreviation="CF"/></FunctionalConstraints>"#)
        .replace("</PresenceConditions>", r#"<PresenceCondition name="MOdataNs"/></PresenceConditions>"#)
        .replace(r#"<CDC name="SPS">"#, r#"<CDC name="SPS"><SubDataObject name="sub" type="DPS" isArray="true" sizeAttribute="width" presCond="O"/><DataAttribute name="width" type="INT32" fc="CF" presCond="O"/>"#)
        .replace("</CDCs>", r#"<CDC name="DPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/><DataAttribute name="dataNs" type="VisString255" fc="EX" presCond="MOdataNs"/></CDC></CDCs>"#);
    let original = Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let extension = Document::parse(br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Extended" version="2020" revision="A" namespaceType="private"><DependsOn id="IEC 61850-7-2" version="2007" revision="B"/></NS>"#, Role::Data, Limits::default(), &mut || Ok(()))?;
    let set = NamespaceSet::resolve(
        [&original, &extension],
        [],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for (covered, expected_unknown) in [(1, true), (2, false)] {
        let instances = (0..covered).map(|index| {
            let value = if index == 0 { "IEC 61850-7-2:2007B" } else { "Extended:2020A" };
            format!(r#"<SDI name="sub" ix="{index}"><DAI name="dataNs"><Val>{value}</Val></DAI></SDI>"#)
        }).collect::<String>();
        let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="context-scopes"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"><DOI name="Ind">INSTANCES</DOI></LN></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA></DOType><DOType id="Sps" cdc="SPS"><SDO name="sub" type="Child" count="width"/><DA name="width" fc="CF" bType="INT32"><Val>2</Val></DA><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType><DOType id="Child" cdc="DPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/><DA name="dataNs" fc="EX" bType="VisString255"/></DOType></DataTypeTemplates></SCL>"#.replace("INSTANCES", &instances);
        let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
        let server = &model.servers()[0];
        let node = server.logical_devices[0].node("GGIO1").ok_or("GGIO1")?;
        let inputs = node
            .objects
            .iter()
            .map(|object| {
                server.namespace_coverage(
                    Selection {
                        domain: "IEDLD",
                        logical_node: "GGIO1",
                        object: &object.name,
                    },
                    &[],
                    NamespaceLimits::default(),
                    &mut || Ok(()),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut calls = 0;
        let result = set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || {
                calls += 1;
                Ok(())
            },
        )?;
        assert!(!result.conflict);
        assert_eq!(result.unresolved, expected_unknown);
        for limits in [
            SetLimits {
                max_bytes: result.reserved_bytes - 1,
                ..SetLimits::default()
            },
            SetLimits {
                max_work: 1,
                ..SetLimits::default()
            },
        ] {
            assert!(matches!(
                set.assess_logical_node(
                    node,
                    &inputs,
                    Rules::Iec71Edition2,
                    RuleSet::Tr9010Edition1,
                    limits,
                    &mut || Ok(())
                ),
                Err(Error::Capacity { .. })
            ));
        }
        let mut interrupted = 0;
        assert!(matches!(
            set.assess_logical_node(
                node,
                &inputs,
                Rules::Iec71Edition2,
                RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || {
                    interrupted += 1;
                    if interrupted == calls {
                        Err(Error::Cancelled)
                    } else {
                        Ok(())
                    }
                }
            ),
            Err(Error::Cancelled)
        ));
        let object = result
            .objects
            .iter()
            .find(|object| {
                object
                    .scopes
                    .iter()
                    .any(|scope| scope.path[0].name.as_ref() == "Ind")
            })
            .ok_or("Ind scopes")?;
        let nested = object
            .scopes
            .iter()
            .filter(|scope| scope.path.len() == 2)
            .collect::<Vec<_>>();
        assert_eq!(
            nested
                .iter()
                .filter(|scope| matches!(scope.position, Position::Instance { .. }))
                .count(),
            covered
        );
        assert!(nested
            .iter()
            .filter(|scope| matches!(scope.position, Position::Instance { .. }))
            .all(|scope| !scope.unresolved && !scope.conflict));
        assert!(nested.iter().any(|scope| matches!(scope.position, Position::Template { remaining_instances: Some(remaining) } if remaining == 2-covered as u64) && scope.unresolved));
        assert!(nested
            .iter()
            .filter(|scope| matches!(scope.position, Position::Instance { .. }))
            .all(|scope| matches!(scope.presence, Some(Assessment::Satisfied))));
        assert!(nested
            .iter()
            .filter(|scope| matches!(scope.position, Position::Template { .. }))
            .all(|scope| matches!(scope.presence, Some(Assessment::Indeterminate))));
    }
    Ok(())
}

/// The exact LLN0 owner makes a condition mandatory; another LN makes it forbidden.
#[test]
fn complete_cdc_ln_context_preserves_mandatory_forbidden_and_standalone_unknown(
) -> Result<(), Box<dyn StdError>> {
    use ng_proto_iec61850::nsd::{
        presence::{Assessment, Usage},
        Kind,
    };
    let source = ORIGINAL.replace("<PresenceCondition name=\"O\"/>", "<PresenceCondition name=\"O\"/><PresenceCondition name=\"MFln0\"/>")
        .replace("name=\"ldNs\" type=\"VisString255\" fc=\"EX\"/>", "name=\"ldNs\" type=\"VisString255\" fc=\"EX\" presCond=\"MFln0\"/>")
        .replace("<LNClasses>", "<LNClasses><LNClass name=\"LLN0\"><DataObject name=\"NamPlt\" type=\"LPL\"/></LNClass>");
    let doc = Document::parse(
        source.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration("IEC 61850-7-2:2007B", "BOOLEAN")?;
    let server = &model.servers()[0];
    for (name, conflict) in [("LLN0", false), ("GGIO1", true)] {
        let node = server.logical_devices[0]
            .node(name)
            .ok_or("complete original LN")?;
        let mut inputs = Vec::new();
        for object in &node.objects {
            inputs.push(server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: name,
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )?);
        }
        let result = set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(result.conflict, conflict);
        assert!(!result.unresolved);
        let object = node.object("NamPlt").ok_or("actual nameplate")?;
        let scope = set.presence_scope(
            doc.definition(Kind::Cdc, "LPL", None)
                .ok_or("original CDC")?,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let without_context =
            scope.assess_data_object(object, SetLimits::default(), &mut || Ok(()))?;
        assert!(matches!(
            without_context.presence,
            Assessment::Indeterminate
        ));
        assert!(without_context.unresolved);
    }
    Ok(())
}

/// Parameterized CDC fields derive their enum from the exact complete LN member original.
#[test]
fn parameterized_cdc_uses_original_underlying_enum_instead_of_local_type_id(
) -> Result<(), Box<dyn StdError>> {
    let original = ORIGINAL.replace("<FunctionalConstraints>", "<Enumerations><Enumeration name=\"ModeKind\"><Literal name=\"on\" literalVal=\"1\"/><Literal name=\"blocked\" literalVal=\"2\"/></Enumeration></Enumerations><FunctionalConstraints>")
        .replace("<CDC name=\"SPS\"><DataAttribute name=\"stVal\" type=\"BOOLEAN\" fc=\"ST\"/></CDC>", "<CDC name=\"ENS\" enumParameterized=\"true\"><DataAttribute name=\"stVal\" typeKind=\"ENUMERATED\" fc=\"ST\"/></CDC>")
        .replace("<DataObject name=\"Ind\" type=\"SPS\"/>", "<DataObject name=\"Ind\" type=\"ENS\" underlyingType=\"ModeKind\"/>");
    let nsd = Document::parse(
        original.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&nsd], [], SetLimits::default(), &mut || Ok(()))?;
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="enum-parameter"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Ens"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA></DOType><DOType id="Ens" cdc="ENS"><DA name="stVal" fc="ST" bType="Enum" type="LocalUnrelatedId"/></DOType><EnumType id="LocalUnrelatedId"><EnumVal ord="1">on</EnumVal><EnumVal ord="2">blocked</EnumVal></EnumType></DataTypeTemplates></SCL>"#;
    let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
    let server = &model.servers()[0];
    let node = server
        .device("IEDLD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?;
    let inputs = node
        .objects
        .iter()
        .map(|object| {
            server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let result = set.assess_logical_node(
        node,
        &inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!result.conflict);
    assert!(
        !result.unresolved,
        "the exact original member supplies a complete CDC enum parameter"
    );
    let data = result.objects[1].data.as_ref().ok_or("CDC missing")?;
    assert_eq!(data.enumerations.len(), 1);
    assert_eq!(
        data.enumerations[0].original.attribute("name"),
        Some("ModeKind")
    );
    let cdc = nsd
        .definition(ng_proto_iec61850::nsd::Kind::Cdc, "ENS", None)
        .ok_or("ENS missing")?;
    let standalone = set.assess_cdc_tree(
        cdc,
        &node.objects[1],
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        standalone.unresolved,
        "standalone CDC context may not infer a parameter from a local EnumType ID"
    );
    for (source, conflict, unknown) in [
        (xml.replace(">blocked<", ">differentMeaning<"), true, false),
        (
            xml.replace("LocalUnrelatedId", "AnotherLocalId"),
            false,
            false,
        ),
    ] {
        let model = SclDocument::parse(source.as_bytes(), SclLimits::default())?.compile()?;
        let server = &model.servers()[0];
        let node = server
            .device("IEDLD")
            .ok_or("LD missing")?
            .node("GGIO1")
            .ok_or("LN missing")?;
        let inputs = node
            .objects
            .iter()
            .map(|object| {
                server.namespace_coverage(
                    Selection {
                        domain: "IEDLD",
                        logical_node: "GGIO1",
                        object: &object.name,
                    },
                    &[],
                    NamespaceLimits::default(),
                    &mut || Ok(()),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let assessed = set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(assessed.conflict, conflict);
        assert_eq!(assessed.unresolved, unknown);
    }
    let kind_original = original
        .replace(
            "enumParameterized=\"true\"",
            "typeKindParameterized=\"true\"",
        )
        .replace(
            "name=\"stVal\" typeKind=\"ENUMERATED\"",
            "name=\"stVal\" typeKind=\"undefined\"",
        )
        .replace(
            "underlyingType=\"ModeKind\"",
            "underlyingTypeKind=\"BASIC\" underlyingType=\"BOOLEAN\"",
        );
    let kind_doc = Document::parse(
        kind_original.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let kind_set = NamespaceSet::resolve([&kind_doc], [], SetLimits::default(), &mut || Ok(()))?;
    let kind_xml = xml.replace(
        "bType=\"Enum\" type=\"LocalUnrelatedId\"",
        "bType=\"BOOLEAN\"",
    );
    let kind_model = SclDocument::parse(kind_xml.as_bytes(), SclLimits::default())?.compile()?;
    let kind_server = &kind_model.servers()[0];
    let kind_node = kind_server
        .device("IEDLD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?;
    let kind_inputs = kind_node
        .objects
        .iter()
        .map(|object| {
            kind_server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let kind = kind_set.assess_logical_node(
        kind_node,
        &kind_inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        !kind.conflict && !kind.unresolved,
        "the original underlyingTypeKind must resolve an otherwise undefined parameter field"
    );
    for (kind, parameter, extra_original, field, conflict, unknown) in [
        ("ENUMERATED", "ModeKind", "", "bType=\"Enum\" type=\"LocalUnrelatedId\"", false, false),
        ("BASIC", "BOOLEAN", "", "bType=\"INT32\"", true, false),
        ("CONSTRUCTED", "RecordType", "<ConstructedAttributes><ConstructedAttribute name=\"RecordType\"><SubDataAttribute name=\"b\" type=\"BOOLEAN\"/></ConstructedAttribute></ConstructedAttributes>", "bType=\"Struct\" type=\"LocalStruct\"", false, false),
    ] {
        let source = original.replace("enumParameterized=\"true\"", "typeKindParameterized=\"true\"").replace("name=\"stVal\" typeKind=\"ENUMERATED\"", "name=\"stVal\" typeKind=\"undefined\"").replace("underlyingType=\"ModeKind\"", &format!("underlyingTypeKind=\"{kind}\" underlyingType=\"{parameter}\"")).replace("<CDCs>", &format!("{extra_original}<CDCs>"));
        let doc = Document::parse(source.as_bytes(), Role::Data, Limits::default(), &mut || Ok(()))?;
        let source_set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
        let source_xml = xml.replace("bType=\"Enum\" type=\"LocalUnrelatedId\"", field).replace("</DataTypeTemplates>", "<DAType id=\"LocalStruct\"><BDA name=\"b\" bType=\"BOOLEAN\"/></DAType></DataTypeTemplates>");
        let source_model = SclDocument::parse(source_xml.as_bytes(), SclLimits::default())?.compile()?;
        let source_server = &source_model.servers()[0];
        let source_node = source_server.device("IEDLD").ok_or("LD missing")?.node("GGIO1").ok_or("LN missing")?;
        let source_inputs = source_node.objects.iter().map(|object| source_server.namespace_coverage(Selection { domain: "IEDLD", logical_node: "GGIO1", object: &object.name },
                    &[],  NamespaceLimits::default(), &mut || Ok(()))).collect::<Result<Vec<_>, _>>()?;
        let assessed = source_set.assess_logical_node(source_node, &source_inputs, Rules::Iec71Edition2, RuleSet::Tr9010Edition1, SetLimits::default(), &mut || Ok(()))?;
        assert_eq!(assessed.conflict, conflict);
        assert_eq!(assessed.unresolved, unknown);
    }
    let nested_original = original.replace("<CDCs>", "<CDCs><CDC name=\"SEQ\"><SubDataObject name=\"e\" type=\"ENS\" underlyingType=\"ModeKind\"/></CDC>").replace("<DataObject name=\"Ind\" type=\"ENS\" underlyingType=\"ModeKind\"/>", "<DataObject name=\"Ind\" type=\"SEQ\"/>");
    let nested_doc = Document::parse(
        nested_original.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let nested_set =
        NamespaceSet::resolve([&nested_doc], [], SetLimits::default(), &mut || Ok(()))?;
    let nested_xml = xml.replace("<DO name=\"Ind\" type=\"Ens\"/>", "<DO name=\"Ind\" type=\"Seq\"/>").replace("<DOType id=\"Ens\"", "<DOType id=\"Seq\" cdc=\"SEQ\"><SDO name=\"e\" type=\"Ens\"/></DOType><DOType id=\"Ens\"");
    let nested_model =
        SclDocument::parse(nested_xml.as_bytes(), SclLimits::default())?.compile()?;
    let nested_node = nested_model.servers()[0]
        .device("IEDLD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?;
    let seq = nested_doc
        .definition(ng_proto_iec61850::nsd::Kind::Cdc, "SEQ", None)
        .ok_or("SEQ missing")?;
    let nested = nested_set.assess_cdc_tree(
        seq,
        &nested_node.objects[1],
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!nested.conflict && !nested.unresolved);
    assert_eq!(nested.containers.len(), 2);
    assert_eq!(
        nested.enumerations.len(),
        1,
        "the nested SDO carries its own original enum parameter"
    );
    let numbered_original = original
        .replace(
            "<PresenceCondition name=\"O\"/>",
            "<PresenceCondition name=\"O\"/><PresenceCondition name=\"Omulti\"/>",
        )
        .replace(
            "type=\"ENS\" underlyingType=\"ModeKind\"/>",
            "type=\"ENS\" underlyingType=\"ModeKind\" presCond=\"Omulti\"/>",
        );
    let numbered_doc = Document::parse(
        numbered_original.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let numbered_set =
        NamespaceSet::resolve([&numbered_doc], [], SetLimits::default(), &mut || Ok(()))?;
    let numbered_xml = xml.replace("DO name=\"Ind\"", "DO name=\"Ind2\"");
    let numbered_model =
        SclDocument::parse(numbered_xml.as_bytes(), SclLimits::default())?.compile()?;
    let numbered_server = &numbered_model.servers()[0];
    let numbered_node = numbered_server
        .device("IEDLD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?;
    let numbered_inputs = numbered_node
        .objects
        .iter()
        .map(|object| {
            numbered_server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let numbered = numbered_set.assess_logical_node(
        numbered_node,
        &numbered_inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!numbered.conflict && !numbered.unresolved);
    assert_eq!(
        numbered
            .membership
            .as_ref()
            .ok_or("members missing")?
            .members[1]
            .number,
        Some(2)
    );
    assert_eq!(
        numbered.objects[1]
            .data
            .as_ref()
            .ok_or("CDC missing")?
            .enumerations
            .len(),
        1
    );
    let no_parameter = original.replace(" underlyingType=\"ModeKind\"", "");
    let doc = Document::parse(
        no_parameter.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let unknown_set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let unknown = unknown_set.assess_logical_node(
        node,
        &inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(unknown.unresolved);
    assert!(!unknown.conflict);
    assert!(matches!(
        set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits {
                max_bytes: result.reserved_bytes - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    let mut calls = 0;
    set.assess_logical_node(
        node,
        &inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    let mut current = 0;
    assert!(matches!(
        set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || {
                current += 1;
                if current == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(Error::Cancelled)
    ));
    Ok(())
}

/// Exact unmodified IEC B6 originals independently exercise the7-4 to7-3 enum parameter edge.
#[test]
#[ignore = "requires independently downloaded immutable IEC original models"]
fn original_b6_ln_member_closes_parameterized_ens_without_claiming_presence_profile(
) -> Result<(), Box<dyn StdError>> {
    let root = std::path::PathBuf::from(std::env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    let mut docs = Vec::new();
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = std::fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B6.Light/IEC_61850-{part}_2007B6.nsd"
        )))?;
        docs.push(Document::parse(
            &bytes,
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?);
    }
    let service = Document::parse(
        &std::fs::read(root.join("IEC_61850-8-1.NSD.2003A4.Light/IEC_61850-8-1_2003A4.snsd"))?,
        Role::Service,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let applicability = Document::parse(
        &std::fs::read(root.join("IEC_61850-8-1.NSD.2003A4.Light/ApplicableServiceNS.AppNS"))?,
        Role::Applicability,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve(
        &docs,
        [ng_proto_iec61850::nsd::set::ServiceBinding {
            service: &service,
            applicability: &applicability,
            data: docs[1]
                .identity()
                .component()
                .ok_or("missing namespace component")?,
            primitives: &[
                ng_proto_iec61850::nsd::set::MappingPrimitive::Octet6,
                ng_proto_iec61850::nsd::set::MappingPrimitive::Octet16,
            ],
        }],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="original-ens"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/><DO name="Beh" type="Ens"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="vendor" fc="DC" bType="VisString255"/><DA name="swRev" fc="DC" bType="VisString255"/><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-4:2007B</Val></DA></DOType><DOType id="Ens" cdc="ENS"><DA name="stVal" fc="ST" bType="Enum" type="DeliberatelyLocalId"/><DA name="q" fc="ST" bType="Quality"/><DA name="t" fc="ST" bType="Timestamp"/></DOType><EnumType id="DeliberatelyLocalId"><EnumVal ord="1">on</EnumVal><EnumVal ord="2">blocked</EnumVal><EnumVal ord="3">test</EnumVal><EnumVal ord="4">test/blocked</EnumVal><EnumVal ord="5">off</EnumVal></EnumType></DataTypeTemplates></SCL>"#;
    let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
    let server = &model.servers()[0];
    let node = server
        .device("IEDLD")
        .ok_or("LD missing")?
        .node("LLN0")
        .ok_or("LN missing")?;
    let inputs = node
        .objects
        .iter()
        .map(|object| {
            server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: "LLN0",
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let result = set.assess_logical_node(
        node,
        &inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let ens = result.objects[1].data.as_ref().ok_or("ENS missing")?;
    assert_eq!(ens.enumerations.len(), 1);
    let parameter = &ens.enumerations[0];
    assert!(parameter
        .original
        .component()
        .zip(docs[2].identity().component())
        .is_some_and(|(actual, expected)| std::ptr::eq(actual, expected)));
    assert_eq!(
        parameter.original.attribute("name"),
        Some("BehaviourModeKind")
    );
    assert_eq!(
        parameter.relationship,
        ng_proto_iec61850::nsd::instance::EnumerationRelationship::Equivalent
    );
    assert!(!ens.containers[0].type_conflict);
    assert!(!ens.containers[0].type_unresolved);
    assert!(
        result.unresolved,
        "rootLD and substitution applicability are still independent missing presence evidence"
    );
    let tracking_xml = xml.replace("</DataTypeTemplates>", r#"<LNodeType id="Tracking" lnClass="LTRK"><DO name="NamPlt" type="TrackingPlate"/><DO name="GocbTrk" type="Gts"/></LNodeType><DOType id="TrackingPlate" cdc="LPL"><DA name="vendor" fc="DC" bType="VisString255"/><DA name="swRev" fc="DC" bType="VisString255"/></DOType><DOType id="Gts" cdc="GTS"><DA name="dstAddress" bType="Struct" type="LocalL2Address" fc="SR"/></DOType><DAType id="LocalL2Address"><BDA name="Addr" bType="Octet64"/><BDA name="PRIORITY" bType="INT8U"/><BDA name="VID" bType="INT16U"/><BDA name="APPID" bType="INT16U"/></DAType></DataTypeTemplates>"#);
    let tracking_xml = tracking_xml.replace("<LN0 lnClass=\"LLN0\" inst=\"\" lnType=\"Zero\"/>", "<LN0 lnClass=\"LLN0\" inst=\"\" lnType=\"Zero\"/><LN lnClass=\"LTRK\" inst=\"1\" lnType=\"Tracking\"/>");
    let tracking_model =
        SclDocument::parse(tracking_xml.as_bytes(), SclLimits::default())?.compile()?;
    let tracking_server = &tracking_model.servers()[0];
    let tracking_node = tracking_server
        .device("IEDLD")
        .ok_or("LD missing")?
        .node("LTRK1")
        .ok_or("tracking LN missing")?;
    let tracking_inputs = tracking_node
        .objects
        .iter()
        .map(|object| {
            tracking_server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: "LTRK1",
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let tracking = set.assess_logical_node(
        tracking_node,
        &tracking_inputs,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let data = tracking.objects[1].data.as_ref().ok_or("GTS missing")?;
    let realization = data.containers[0].assessment.attributes[0]
        .resolved_type
        .ok_or("GTS realization missing")?;
    assert_eq!(realization.attribute("name"), Some("PhyComAddrL2"));
    assert!(realization
        .component()
        .zip(service.identity().component())
        .is_some_and(|(actual, expected)| std::ptr::eq(actual, expected)));
    assert_eq!(data.structures.len(), 1);
    assert!(
        data.structures[0]
            .fields
            .iter()
            .any(|field| field.node.name.as_ref() == "Addr" && field.type_agreement == Some(false)),
        "an actual Octet64 declaration must conflict with the exact Octet6 mapping primitive"
    );
    assert!(tracking.conflict || tracking.unresolved, "incomplete service tracking members and exact octet width remain independently unqualified");
    let control_xml = xml.replace("</DataTypeTemplates>", r#"<LNodeType id="Control" lnClass="GGIO"><DO name="Ctl" type="Spc"/></LNodeType><DOType id="Spc" cdc="SPC"><DA name="Oper" bType="Struct" type="LocalOper" fc="CO"/></DOType><DAType id="LocalOper"><BDA name="ctlVal" bType="BOOLEAN"/></DAType></DataTypeTemplates>"#).replace("<LN0 lnClass=\"LLN0\" inst=\"\" lnType=\"Zero\"/>", "<LN0 lnClass=\"LLN0\" inst=\"\" lnType=\"Zero\"/><LN lnClass=\"GGIO\" inst=\"1\" lnType=\"Control\"/>");
    let control_model =
        SclDocument::parse(control_xml.as_bytes(), SclLimits::default())?.compile()?;
    let control_object = &control_model.servers()[0]
        .device("IEDLD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?
        .objects[0];
    let control_cdc = docs[1]
        .definition(ng_proto_iec61850::nsd::Kind::Cdc, "SPC", None)
        .ok_or("SPC missing")?;
    let control = set.assess_cdc_tree(
        control_cdc,
        control_object,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let operation = control
        .structures
        .iter()
        .find(|structure| {
            structure
                .fields
                .iter()
                .any(|field| field.node.name.as_ref() == "ctlVal")
        })
        .ok_or("Oper structure missing")?;
    let ctl_value = operation
        .fields
        .iter()
        .find(|field| field.node.name.as_ref() == "ctlVal")
        .ok_or("ctlVal missing")?;
    assert_eq!(ctl_value.type_agreement, Some(true));
    assert_eq!(
        ctl_value
            .resolved_type
            .and_then(|original| original.attribute("name")),
        Some("BOOLEAN")
    );
    assert!(
        control.conflict,
        "omitted mandatory Oper fields remain a known violation despite the resolved parameter"
    );
    Ok(())
}

/// Each input is a complete canonical SCL graph with independent original ownership.
fn declaration(
    base: &str,
    primitive: &str,
) -> Result<ng_proto_iec61850::engineering::Model, Box<dyn StdError>> {
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="whole-ln-source"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>{base}</Val></DA></DOType><DOType id="Sps" cdc="SPS"><DA name="stVal" fc="ST" bType="{primitive}"/></DOType></DataTypeTemplates></SCL>"#
    );
    Ok(SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}

#[test]
fn joined_actual_ln_namespace_membership_and_cdc_types_keep_complete_evidence(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    for (base, primitive, conflict, unresolved) in [
        ("IEC 61850-7-2:2007B", "BOOLEAN", false, false),
        ("IEC 61850-7-2:2007B", "INT32", true, false),
        ("Missing:2007B", "BOOLEAN", false, true),
    ] {
        let model = declaration(base, primitive)?;
        let server = &model.servers()[0];
        let node = server.logical_devices[0].node("GGIO1").ok_or("LN")?;
        let mut namespaces = Vec::new();
        for object in &node.objects {
            namespaces.push(server.namespace_coverage(
                Selection {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )?);
        }
        let result = set.assess_logical_node(
            node,
            &namespaces,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(result.objects.len(), node.objects.len());
        assert_eq!(result.conflict, conflict);
        assert_eq!(result.unresolved, unresolved);
        let object = result.objects.last().ok_or("complete object result")?;
        assert_eq!(object.conflict, conflict);
        assert_eq!(object.unresolved, unresolved);
        assert_eq!(result.membership.is_some(), !unresolved);
        assert!(matches!(
            set.assess_logical_node(
                node,
                &namespaces[..1],
                Rules::Iec71Edition2,
                RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || Ok(())
            ),
            Err(Error::Reference { .. })
        ));
        namespaces.swap(0, 1);
        assert!(matches!(
            set.assess_logical_node(
                node,
                &namespaces,
                Rules::Iec71Edition2,
                RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || Ok(())
            ),
            Err(Error::Reference { .. })
        ));
    }
    Ok(())
}

#[test]
fn joined_ln_budget_and_last_cancellation_cover_every_stage() -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration("IEC 61850-7-2:2007B", "BOOLEAN")?;
    let server = &model.servers()[0];
    let node = server.logical_devices[0].node("GGIO1").ok_or("LN")?;
    let mut namespaces = Vec::new();
    for object in &node.objects {
        namespaces.push(server.namespace_coverage(
            Selection {
                domain: "IEDLD",
                logical_node: "GGIO1",
                object: &object.name,
            },
            &[],
            NamespaceLimits::default(),
            &mut || Ok(()),
        )?);
    }
    let mut calls = 0;
    let result = set.assess_logical_node(
        node,
        &namespaces,
        Rules::Iec71Edition2,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    for limits in [
        SetLimits {
            max_work: 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: result.reserved_bytes - 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.assess_logical_node(
                node,
                &namespaces,
                Rules::Iec71Edition2,
                RuleSet::Tr9010Edition1,
                limits,
                &mut || Ok(())
            ),
            Err(Error::Capacity { .. })
        ));
    }
    let mut now = 0;
    let foreign = declaration("IEC 61850-7-2:2007B", "BOOLEAN")?;
    let foreign_server = &foreign.servers()[0];
    let foreign_node = foreign_server.logical_devices[0]
        .node("GGIO1")
        .ok_or("foreign LN")?;
    let mut foreign_namespaces = Vec::new();
    for object in &foreign_node.objects {
        foreign_namespaces.push(foreign_server.namespace_coverage(
            Selection {
                domain: "IEDLD",
                logical_node: "GGIO1",
                object: &object.name,
            },
            &[],
            NamespaceLimits::default(),
            &mut || Ok(()),
        )?);
    }
    assert!(matches!(
        set.assess_logical_node(
            node,
            &foreign_namespaces,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    assert!(matches!(
        set.assess_logical_node(
            node,
            &namespaces,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || {
                now += 1;
                if now == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(Error::Cancelled)
    ));
    Ok(())
}

/// Independent LN success cannot replenish a whole logical device's traversal allowance.
#[test]
fn whole_device_requires_all_lns_and_shares_work_until_the_final_checkpoint(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration("IEC 61850-7-2:2007B", "BOOLEAN")?;
    let server = &model.servers()[0];
    let device = &server.logical_devices[0];
    let mut inputs = Vec::new();
    let mut extraction_work = 0;
    for node in &device.logical_nodes {
        let mut declarations = Vec::new();
        for object in &node.objects {
            let value = server.namespace_coverage(
                Selection {
                    domain: &device.domain,
                    logical_node: &node.name,
                    object: &object.name,
                },
                &[],
                NamespaceLimits::default(),
                &mut || Ok(()),
            )?;
            extraction_work += value.work_used;
            declarations.push(value);
        }
        inputs.push(declarations);
    }
    assert!(extraction_work > 0);
    let mut calls = 0;
    let result = set.assess_logical_device(
        device,
        &inputs,
        ng_proto_iec61850::nsd::logical_node::DeviceContext {
            namespace_rules: Rules::Iec71Edition2,
            presence_rules: RuleSet::Tr9010Edition1,
            profile: None,
        },
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    assert_eq!(result.logical_nodes.len(), device.logical_nodes.len());
    assert!(result.work_used > 1);
    assert!(matches!(
        set.assess_logical_device(
            device,
            &inputs[..1],
            ng_proto_iec61850::nsd::logical_node::DeviceContext {
                namespace_rules: Rules::Iec71Edition2,
                presence_rules: RuleSet::Tr9010Edition1,
                profile: None
            },
            SetLimits::default(),
            &mut || Ok(()),
        ),
        Err(Error::Reference { .. })
    ));
    assert!(matches!(
        set.assess_logical_device(
            device,
            &inputs,
            ng_proto_iec61850::nsd::logical_node::DeviceContext {
                namespace_rules: Rules::Iec71Edition2,
                presence_rules: RuleSet::Tr9010Edition1,
                profile: None
            },
            SetLimits {
                max_work: result.work_used - 1,
                ..SetLimits::default()
            },
            &mut || Ok(()),
        ),
        Err(Error::Capacity { .. })
    ));
    let exact = set.assess_logical_device(
        device,
        &inputs,
        ng_proto_iec61850::nsd::logical_node::DeviceContext {
            namespace_rules: Rules::Iec71Edition2,
            presence_rules: RuleSet::Tr9010Edition1,
            profile: None,
        },
        SetLimits {
            max_work: result.work_used,
            ..SetLimits::default()
        },
        &mut || Ok(()),
    )?;
    assert_eq!(exact.work_used, result.work_used);
    let mut now = 0;
    assert!(matches!(
        set.assess_logical_device(
            device,
            &inputs,
            ng_proto_iec61850::nsd::logical_node::DeviceContext {
                namespace_rules: Rules::Iec71Edition2,
                presence_rules: RuleSet::Tr9010Edition1,
                profile: None
            },
            SetLimits::default(),
            &mut || {
                now += 1;
                if now == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            },
        ),
        Err(Error::Cancelled)
    ));
    inputs.swap(0, 1);
    assert!(matches!(
        set.assess_logical_device(
            device,
            &inputs,
            ng_proto_iec61850::nsd::logical_node::DeviceContext {
                namespace_rules: Rules::Iec71Edition2,
                presence_rules: RuleSet::Tr9010Edition1,
                profile: None
            },
            SetLimits::default(),
            &mut || Ok(()),
        ),
        Err(Error::Reference { .. })
    ));
    Ok(())
}

/// Namespace ownership is checked for every actual SDO scope, including unused template defaults.
#[test]
fn nested_scope_owner_conflicts_and_full_template_coverage_reach_the_root_summary(
) -> Result<(), Box<dyn StdError>> {
    let xml = ORIGINAL
        .replace(r#"<CDC name="SPS">"#, r#"<CDC name="SPS"><SubDataObject name="sub" type="DPS" isArray="true" sizeAttribute="width" presCond="O"/><DataAttribute name="width" type="INT32" fc="CF" presCond="O"/>"#)
        .replace("</CDCs>", r#"<CDC name="DPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/><DataAttribute name="dataNs" type="VisString255" fc="EX" presCond="O"/></CDC></CDCs>"#);
    let xml = xml
        .replace("</BasicTypes>", r#"<BasicType name="INT32"/></BasicTypes>"#)
        .replace(
            "</FunctionalConstraints>",
            r#"<FunctionalConstraint abbreviation="CF"/></FunctionalConstraints>"#,
        );
    let original = Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let other = Document::parse(
        xml.replace("id=\"IEC 61850-7-2\"", "id=\"Other\"")
            .as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve(
        [&original, &other],
        [],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for (covered, expected_conflict) in [(1, true), (2, false)] {
        let instances = (0..covered).map(|index| format!(r#"<SDI name="sub" ix="{index}"><DAI name="dataNs"><Val>IEC 61850-7-2:2007B</Val></DAI></SDI>"#)).collect::<String>();
        let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="scope-owner"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"><DOI name="Ind">INSTANCES</DOI></LN></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>IEC 61850-7-2:2007B</Val></DA></DOType><DOType id="Sps" cdc="SPS"><SDO name="sub" type="Child" count="width"/><DA name="width" fc="CF" bType="INT32"><Val>2</Val></DA><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType><DOType id="Child" cdc="DPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/><DA name="dataNs" fc="EX" bType="VisString255"><Val>Other:2007B</Val></DA></DOType></DataTypeTemplates></SCL>"#.replace("INSTANCES", &instances);
        let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
        let server = &model.servers()[0];
        let node = server.logical_devices[0].node("GGIO1").ok_or("GGIO1")?;
        let inputs = node
            .objects
            .iter()
            .map(|object| {
                server.namespace_coverage(
                    Selection {
                        domain: "IEDLD",
                        logical_node: "GGIO1",
                        object: &object.name,
                    },
                    &[],
                    NamespaceLimits::default(),
                    &mut || Ok(()),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let result = set.assess_logical_node(
            node,
            &inputs,
            Rules::Iec71Edition2,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(result.conflict, expected_conflict);
        assert_eq!(result.objects[1].conflict, expected_conflict);
        let scopes = &result.objects[1].scopes;
        assert_eq!(scopes.len(), 2 + covered);
        assert!(scopes[1].conflict);
        assert!(matches!(scopes[1].position,
            ng_proto_iec61850::engineering::namespace::coverage::Position::Template { remaining_instances: Some(remaining) }
                if remaining == (2 - covered) as u64));
        assert!(scopes[2..].iter().all(|scope| !scope.conflict));
    }
    Ok(())
}
