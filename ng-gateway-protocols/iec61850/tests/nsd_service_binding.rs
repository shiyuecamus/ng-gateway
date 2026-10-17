//! Service applicability and mapping closure retain exact immutable original owners.

use ng_proto_iec61850::nsd::{
    set::{Limits as SetLimits, MappingPrimitive, NamespaceSet, ServiceBinding},
    ComponentIdentity, Document, Error, Kind, Limits, Role,
};
use std::{env, error::Error as StdError, fs, path::PathBuf};

const DATA: &str = r#"<BasicTypes><BasicType name="BOOLEAN"/><BasicType name="PhyComAddr"/></BasicTypes>
<FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints>
<PresenceConditions><PresenceCondition name="M"/></PresenceConditions>
<CDCs><CDC name="SPC"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/><ServiceParameter name="ctlVal" type="BOOLEAN"/></CDC>
<CDC name="GTS" typeKindParameterized="true"><DataAttribute name="dstAddress" typeKind="SCSM" fc="ST"/></CDC></CDCs>"#;

const SERVICE: &str = r#"<FunctionalConstraints><FunctionalConstraint abbreviation="CO"/></FunctionalConstraints>
<ServiceTypeRealizations><ServiceTypeRealization name="PhyComAddrL2" realize="PhyComAddr"><SubDataAttribute name="Addr" type="BOOLEAN"/></ServiceTypeRealization>
<ServiceTypeRealization name="PhyComAddrUDP" realize="PhyComAddr"><SubDataAttribute name="Addr" type="BOOLEAN"/></ServiceTypeRealization></ServiceTypeRealizations>
<ServiceConstructedAttributes><ServiceConstructedAttribute name="Oper" typeKindParameterized="true"><SubDataAttribute name="ctlVal" typeKind="undefined"/></ServiceConstructedAttribute></ServiceConstructedAttributes>
<ServiceCDCs><ServiceCDC cdc="SPC"><ServiceDataAttribute name="Oper" typeKind="CONSTRUCTED" type="Oper" fc="CO" underlyingTypeKind="BASIC" underlyingType="BOOLEAN"/></ServiceCDC></ServiceCDCs>"#;

/// A complete LN supplies the exact selected SCSM realization; local structure IDs never select it.
#[test]
fn complete_ln_scsm_parameter_resolves_the_exact_applicable_service_original(
) -> Result<(), Box<dyn StdError>> {
    let standard = parse(
        Role::Data,
        r#"id="IEC 61850-7-2" version="2007" revision="B" release="6""#,
        r#"<BasicTypes><BasicType name="BOOLEAN"/><BasicType name="VisString255"/><BasicType name="PhyComAddr"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/><FunctionalConstraint abbreviation="EX"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions>"#,
    )?;
    let data = parse(
        Role::Data,
        r#"id="Data" version="2007" revision="B" release="6""#,
        r#"<DependsOn id="IEC 61850-7-2" version="2007" revision="B"/><CDCs><CDC name="LPL"><DataAttribute name="ldNs" type="VisString255" fc="EX"/></CDC><CDC name="GTS" typeKindParameterized="true"><DataAttribute name="dstAddress" typeKind="SCSM" fc="ST"/></CDC></CDCs><LNClasses><LNClass name="LTRK"><DataObject name="NamPlt" type="LPL"/><DataObject name="GocbTrk" type="GTS" underlyingTypeKind="SCSM" underlyingType="PhyComAddrL2"/></LNClass></LNClasses>"#,
    )?;
    let service = parse(
        Role::Service,
        r#"id="Mapping" version="2003" release="4""#,
        SERVICE
            .split("<ServiceCDCs>")
            .next()
            .ok_or("service realization missing")?,
    )?;
    let applicability = parse(
        Role::Applicability,
        r#"version="2" date="2025-04-28T12:00:00Z""#,
        r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/></ServiceNsUsage>"#,
    )?;
    let set = NamespaceSet::resolve(
        [&standard, &data],
        [ServiceBinding {
            service: &service,
            applicability: &applicability,
            data: component(&data)?,
            primitives: &[],
        }],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="scsm-parameter"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="LTRK" inst="1" lnType="Track"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Track" lnClass="LTRK"><DO name="NamPlt" type="Plate"/><DO name="GocbTrk" type="TrackCdc"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" bType="VisString255" fc="EX"><Val>Data:2007B</Val></DA></DOType><DOType id="TrackCdc" cdc="GTS"><DA name="dstAddress" bType="Struct" type="LocalAddress" fc="ST"/></DOType><DAType id="LocalAddress"><BDA name="Addr" bType="BOOLEAN"/></DAType></DataTypeTemplates></SCL>"#;
    let model = ng_proto_iec61850::scl::Document::parse(
        xml.as_bytes(),
        ng_proto_iec61850::scl::Limits::default(),
    )?
    .compile()?;
    let server = &model.servers()[0];
    let node = server
        .device("ILD")
        .ok_or("LD missing")?
        .node("LTRK1")
        .ok_or("LN missing")?;
    let inputs = node
        .objects
        .iter()
        .map(|object| {
            server.namespace_coverage(
                ng_proto_iec61850::engineering::namespace::coverage::Selection {
                    domain: "ILD",
                    logical_node: "LTRK1",
                    object: &object.name,
                },
                &[],
                ng_proto_iec61850::engineering::namespace::coverage::Limits::default(),
                &mut || Ok(()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let result = set.assess_logical_node(
        node,
        &inputs,
        ng_proto_iec61850::nsd::namespace::Rules::Iec71Edition2,
        ng_proto_iec61850::nsd::presence::RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(!result.conflict && !result.unresolved);
    let cdc = result.objects[1].data.as_ref().ok_or("CDC missing")?;
    let target = cdc.containers[0].assessment.attributes[0]
        .resolved_type
        .ok_or("resolved realization missing")?;
    assert_eq!(target.attribute("name"), Some("PhyComAddrL2"));
    assert!(target
        .component()
        .zip(service.identity().component())
        .is_some_and(|(actual, expected)| std::ptr::eq(actual, expected)));
    Ok(())
}

/// The exact applicable ServiceDataAttribute supplies Oper's type parameter under full CDC assessment.
#[test]
fn service_constructed_oper_preserves_its_underlying_parameter() -> Result<(), Box<dyn StdError>> {
    let standard = parse(
        Role::Data,
        r#"id="IEC 61850-7-2" version="2007" revision="B" release="6""#,
        r#"<BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions>"#,
    )?;
    let data = parse(Role::Data, r#"id="Data" version="2007" revision="B" release="6""#, &format!(r#"<DependsOn id="IEC 61850-7-2" version="2007" revision="B"/>{DATA}"#).replace("<BasicTypes><BasicType name=\"BOOLEAN\"/><BasicType name=\"PhyComAddr\"/></BasicTypes>", "<BasicTypes><BasicType name=\"PhyComAddr\"/></BasicTypes>").replace("<FunctionalConstraints><FunctionalConstraint abbreviation=\"ST\"/></FunctionalConstraints>", "").replace("<PresenceConditions><PresenceCondition name=\"M\"/></PresenceConditions>", ""))?;
    let service = parse(
        Role::Service,
        r#"id="Mapping" version="2003" release="4""#,
        SERVICE,
    )?;
    let app = parse(
        Role::Applicability,
        r#"version="2" date="2025-04-28T12:00:00Z""#,
        r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/></ServiceNsUsage>"#,
    )?;
    let set = NamespaceSet::resolve(
        [&standard, &data],
        [ServiceBinding {
            service: &service,
            applicability: &app,
            data: component(&data)?,
            primitives: &[],
        }],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="service-parameter"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"/><LNodeType id="Gio" lnClass="GGIO"><DO name="Ctl" type="Spc"/></LNodeType><DOType id="Spc" cdc="SPC"><DA name="stVal" bType="BOOLEAN" fc="ST"/><DA name="Oper" bType="Struct" type="LocalOper" fc="CO"/></DOType><DAType id="LocalOper"><BDA name="ctlVal" bType="BOOLEAN"/></DAType></DataTypeTemplates></SCL>"#;
    let model = ng_proto_iec61850::scl::Document::parse(
        xml.as_bytes(),
        ng_proto_iec61850::scl::Limits::default(),
    )?
    .compile()?;
    let object = &model.servers()[0]
        .device("ILD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?
        .objects[0];
    let cdc = data
        .definition(Kind::Cdc, "SPC", None)
        .ok_or("CDC missing")?;
    let result = set.assess_cdc_tree(
        cdc,
        object,
        ng_proto_iec61850::nsd::presence::RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        !result.conflict && !result.unresolved,
        "service parameter source must reach the complete Oper child structure"
    );
    assert_eq!(result.structures.len(), 1);
    let field = &result.structures[0].fields[0];
    assert_eq!(field.node.name.as_ref(), "ctlVal");
    assert_eq!(field.type_agreement, Some(true));
    assert_eq!(
        field
            .resolved_type
            .and_then(|value| value.attribute("name")),
        Some("BOOLEAN")
    );
    let wrong_xml = xml.replace(
        "<BDA name=\"ctlVal\" bType=\"BOOLEAN\"/>",
        "<BDA name=\"ctlVal\" bType=\"INT32\"/>",
    );
    let wrong_model = ng_proto_iec61850::scl::Document::parse(
        wrong_xml.as_bytes(),
        ng_proto_iec61850::scl::Limits::default(),
    )?
    .compile()?;
    let wrong_object = &wrong_model.servers()[0]
        .device("ILD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?
        .objects[0];
    let wrong = set.assess_cdc_tree(
        cdc,
        wrong_object,
        ng_proto_iec61850::nsd::presence::RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(wrong.conflict && !wrong.unresolved);
    assert!(matches!(
        set.assess_cdc_tree(
            cdc,
            object,
            ng_proto_iec61850::nsd::presence::RuleSet::Tr9010Edition1,
            SetLimits {
                max_bytes: result.reserved_bytes - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    let mut calls = 0;
    set.assess_cdc_tree(
        cdc,
        object,
        ng_proto_iec61850::nsd::presence::RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    let mut current = 0;
    assert!(matches!(
        set.assess_cdc_tree(
            cdc,
            object,
            ng_proto_iec61850::nsd::presence::RuleSet::Tr9010Edition1,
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
    let raw_parameter_xml = xml.replace(
        "<DA name=\"Oper\"",
        "<DA name=\"ctlVal\" bType=\"BOOLEAN\" fc=\"CO\"/><DA name=\"Oper\"",
    );
    let raw_parameter_model = ng_proto_iec61850::scl::Document::parse(
        raw_parameter_xml.as_bytes(),
        ng_proto_iec61850::scl::Limits::default(),
    )?
    .compile()?;
    let raw_parameter_object = &raw_parameter_model.servers()[0]
        .device("ILD")
        .ok_or("LD missing")?
        .node("GGIO1")
        .ok_or("LN missing")?
        .objects[0];
    assert!(
        matches!(
            set.assess_cdc_tree(
                cdc,
                raw_parameter_object,
                ng_proto_iec61850::nsd::presence::RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || Ok(())
            ),
            Err(Error::Reference { .. })
        ),
        "an abstract ServiceParameter must not acquire a fabricated top-level MMS data attribute"
    );
    Ok(())
}

/// Fixtures represent explicit B6 roles; the host owns the independent XSD validation gate.
fn parse(role: Role, attributes: &str, body: &str) -> Result<Document, Error> {
    let root = match role {
        Role::Data => "NS",
        Role::Service => "ServiceNS",
        Role::Applicability => "ApplicableServiceNS",
    };
    let source = format!(
        r#"<{root} xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" {attributes}>
<Copyright><Notice>Synthetic mapping source</Notice><License uri="https://example.invalid/license" kind="Standard"/></Copyright>{body}</{root}>"#
    );
    Document::parse(source.as_bytes(), role, Limits::default(), &mut || Ok(()))
}

/// Borrow the actual parsed component; tests never manufacture an admitted definition.
fn component(original: &Document) -> Result<&ComponentIdentity, Box<dyn StdError>> {
    original
        .identity()
        .component()
        .ok_or_else(|| "missing component".into())
}

/// Only the selected original combination is required; unused alternatives do not load models.
#[test]
fn exact_applicability_allows_explicit_realizations_and_control_parameters(
) -> Result<(), Box<dyn StdError>> {
    let data = parse(
        Role::Data,
        r#"id="Data" version="2007" revision="B" release="6""#,
        DATA,
    )?;
    let model = parse(
        Role::Data,
        r#"id="Model" version="2007" revision="B""#,
        r#"<DependsOn id="Data" version="2007" revision="B"/><LNClasses><LNClass name="LTRK"><DataObject name="GocbTrk" type="GTS" underlyingTypeKind="SCSM" underlyingType="PhyComAddrL2"/>
<DataObject name="GocbUdpTrk" type="GTS" underlyingTypeKind="SCSM" underlyingType="PhyComAddrUDP"/></LNClass></LNClasses>"#,
    )?;
    let service = parse(
        Role::Service,
        r#"id="Mapping" version="2003" release="4""#,
        SERVICE,
    )?;
    let app = parse(
        Role::Applicability,
        r#"version="2" date="2025-04-28T12:00:00Z""#,
        r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/><AppliesTo id="Data" version="2007" revision="B" release="5"/></ServiceNsUsage>"#,
    )?;
    let binding = ServiceBinding {
        service: &service,
        applicability: &app,
        data: component(&data)?,
        primitives: &[],
    };
    let set = NamespaceSet::resolve(
        [&data, &model],
        [binding],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for name in ["PhyComAddrL2", "PhyComAddrUDP"] {
        let original = set
            .service_definition(
                component(&service)?,
                Kind::ServiceTypeRealization,
                name,
                None,
            )
            .ok_or("missing chosen realization")?;
        assert_eq!(original.attribute("realize"), Some("PhyComAddr"));
        assert_eq!(original.component(), Some(component(&service)?));
    }
    assert!(set
        .definition(
            &component(&data)?.namespace,
            Kind::ServiceConstructedAttribute,
            "Oper",
            None
        )
        .is_none());
    assert!(matches!(
        NamespaceSet::resolve([&data, &model], [], SetLimits::default(), &mut || Ok(())),
        Err(Error::Unsupported { .. })
    ));
    Ok(())
}

/// Release/stage/role mismatches cannot be repaired by latest-release or root defaults.
#[test]
fn applicability_mismatch_and_competing_bindings_deny_without_selection(
) -> Result<(), Box<dyn StdError>> {
    let data = parse(
        Role::Data,
        r#"id="Data" version="2007" revision="B" release="6""#,
        DATA,
    )?;
    let service = parse(
        Role::Service,
        r#"id="Mapping" version="2003" release="4""#,
        SERVICE,
    )?;
    for target in [
        r#"id="Data" version="2007" revision="B" release="5""#,
        r#"id="Data" version="2007" revision="B" publicationStage="draftIS""#,
        r#"id="Data" version="2007" revision="A" release="6""#,
    ] {
        let app = parse(
            Role::Applicability,
            r#"version="2" date="2025-04-28T12:00:00Z""#,
            &format!(
                r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo {target}/></ServiceNsUsage>"#
            ),
        )?;
        assert!(matches!(
            NamespaceSet::resolve(
                [&data],
                [ServiceBinding {
                    service: &service,
                    applicability: &app,
                    data: component(&data)?,
                    primitives: &[],
                }],
                SetLimits::default(),
                &mut || Ok(())
            ),
            Err(Error::Dependency { .. })
        ));
    }
    let app = parse(
        Role::Applicability,
        r#"version="2" date="2025-04-28T12:00:00Z""#,
        r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/></ServiceNsUsage>"#,
    )?;
    let binding = ServiceBinding {
        service: &service,
        applicability: &app,
        data: component(&data)?,
        primitives: &[],
    };
    assert!(matches!(
        NamespaceSet::resolve(
            [&data],
            [binding, binding],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Dependency { .. })
    ));
    assert!(matches!(
        NamespaceSet::resolve(
            [&data],
            [ServiceBinding {
                service: &data,
                ..binding
            }],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        NamespaceSet::resolve(
            [&data],
            [ServiceBinding {
                applicability: &service,
                ..binding
            }],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Invalid { .. })
    ));
    Ok(())
}

/// Mapping references, recursion, field replacement and control-type contradictions deny fully.
#[test]
fn malformed_service_graphs_return_no_partial_mapping() -> Result<(), Box<dyn StdError>> {
    let data = parse(
        Role::Data,
        r#"id="Data" version="2007" revision="B" release="6""#,
        DATA,
    )?;
    let app = parse(
        Role::Applicability,
        r#"version="2" date="2025-04-28T12:00:00Z""#,
        r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/></ServiceNsUsage>"#,
    )?;
    for source in [
        SERVICE.replace("realize=\"PhyComAddr\"", "realize=\"Missing\""),
        SERVICE.replace("cdc=\"SPC\"", "cdc=\"Missing\""),
        SERVICE.replace("fc=\"CO\"", "fc=\"Missing\""),
        SERVICE.replace("name=\"Oper\" typeKind=\"CONSTRUCTED\"", "name=\"stVal\" typeKind=\"CONSTRUCTED\""),
        SERVICE.replace("underlyingTypeKind=\"BASIC\"", "underlyingTypeKind=\"ENUMERATED\""),
        SERVICE.replace("type=\"BOOLEAN\"", "type=\"Missing\""),
        SERVICE.replace("<SubDataAttribute name=\"ctlVal\" typeKind=\"undefined\"/>", "<SubDataAttribute name=\"ctlVal\" typeKind=\"undefined\"/><SubDataAttribute name=\"next\" typeKind=\"CONSTRUCTED\" type=\"Oper\"/>"),
    ] {
        let service = parse(Role::Service,r#"id="Mapping" version="2003" release="4""#,&source)?;
        assert!(matches!(NamespaceSet::resolve([&data], [ServiceBinding { service: &service, applicability: &app, data: component(&data)?, primitives: &[] }], SetLimits::default(), &mut || Ok(())),Err(Error::Reference { .. })));
    }
    Ok(())
}

/// Shared budget includes service/applicability owners, repeated lookups and final cancellation.
#[test]
fn service_graph_budget_and_authority_cover_complete_construction() -> Result<(), Box<dyn StdError>>
{
    let data = parse(
        Role::Data,
        r#"id="Data" version="2007" revision="B" release="6""#,
        DATA,
    )?;
    let service = parse(
        Role::Service,
        r#"id="Mapping" version="2003" release="4""#,
        SERVICE,
    )?;
    let app = parse(
        Role::Applicability,
        r#"version="2" date="2025-04-28T12:00:00Z""#,
        r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/></ServiceNsUsage>"#,
    )?;
    let binding = ServiceBinding {
        service: &service,
        applicability: &app,
        data: component(&data)?,
        primitives: &[],
    };
    let mut calls = 0;
    let set = NamespaceSet::resolve([&data], [binding], SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    assert!(
        set.reserved_bytes()
            > data.retained_bytes() + service.retained_bytes() + app.retained_bytes()
    );
    for limits in [
        SetLimits {
            max_work: 4,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: set.reserved_bytes() - 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            NamespaceSet::resolve([&data], [binding], limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut current = 0;
    assert!(matches!(
        NamespaceSet::resolve([&data], [binding], SetLimits::default(), &mut || {
            current += 1;
            if current == calls {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    Ok(())
}

/// Service-local primitives and duplicate realization names never widen a data import scope.
#[test]
fn mapping_primitives_and_ambiguous_realizations_preserve_service_scope(
) -> Result<(), Box<dyn StdError>> {
    let data = parse(
        Role::Data,
        r#"id="Data" version="2007" revision="B" release="6""#,
        DATA,
    )?;
    let model = parse(
        Role::Data,
        r#"id="Model" version="2007" revision="B""#,
        r#"<DependsOn id="Data" version="2007" revision="B"/><LNClasses><LNClass name="LTRK"><DataObject name="GocbTrk" type="GTS" underlyingTypeKind="SCSM" underlyingType="PhyComAddrL2"/></LNClass></LNClasses>"#,
    )?;
    let first = parse(
        Role::Service,
        r#"id="Mapping" version="2003" release="4""#,
        SERVICE,
    )?;
    let second = parse(
        Role::Service,
        r#"id="OtherMapping" version="2003" release="1""#,
        SERVICE,
    )?;
    let app = parse(
        Role::Applicability,
        r#"version="2" date="2025-04-28T12:00:00Z""#,
        r#"<ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/></ServiceNsUsage><ServiceNsUsage id="OtherMapping" version="2003"><AppliesTo id="Data" version="2007" revision="B" release="6"/></ServiceNsUsage>"#,
    )?;
    let binding = ServiceBinding {
        service: &first,
        applicability: &app,
        data: component(&data)?,
        primitives: &[],
    };
    assert!(matches!(
        NamespaceSet::resolve(
            [&data, &model],
            [
                binding,
                ServiceBinding {
                    service: &second,
                    ..binding
                }
            ],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference {
            reason: "realization name is ambiguous across applicable service namespaces",
            ..
        })
    ));
    let octets = parse(
        Role::Service,
        r#"id="Mapping" version="2003" release="4""#,
        &SERVICE.replace(
            "name=\"Addr\" type=\"BOOLEAN\"",
            "name=\"Addr\" type=\"Octet6\"",
        ),
    )?;
    let binding = ServiceBinding {
        service: &octets,
        primitives: &[MappingPrimitive::Octet6],
        ..binding
    };
    let set = NamespaceSet::resolve(
        [&data, &model],
        [binding],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(set
        .definition(
            &component(&data)?.namespace,
            Kind::BasicType,
            "Octet6",
            None
        )
        .is_none());
    let escaped = parse(
        Role::Data,
        r#"id="Model" version="2007" revision="B""#,
        r#"<DependsOn id="Data" version="2007" revision="B"/><ConstructedAttributes><ConstructedAttribute name="Escaped"><SubDataAttribute name="Addr" type="Octet6"/></ConstructedAttribute></ConstructedAttributes>"#,
    )?;
    assert!(matches!(
        NamespaceSet::resolve(
            [&data, &escaped],
            [binding],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    assert!(matches!(
        NamespaceSet::resolve(
            [&data],
            [ServiceBinding {
                primitives: &[MappingPrimitive::Octet6, MappingPrimitive::Octet6],
                ..binding
            }],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Duplicate { .. })
    ));
    Ok(())
}

/// Actual IEC originals qualify only with explicit mapping primitives and exact applicability.
#[test]
#[ignore = "requires independently downloaded IEC originals; never substitutes repaired originals"]
fn official_b6_data_and_a4_service_applicability_are_cross_checked() -> Result<(), Box<dyn StdError>>
{
    let root = PathBuf::from(env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    let mut data = Vec::new();
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B6.Light/IEC_61850-{part}_2007B6.nsd"
        )))?;
        data.push(Document::parse(
            &bytes,
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?);
    }
    let bytes = fs::read(root.join("IEC_61850-8-1.NSD.2003A4.Light/IEC_61850-8-1_2003A4.snsd"))?;
    let service = Document::parse(&bytes, Role::Service, Limits::default(), &mut || Ok(()))?;
    let bytes = fs::read(root.join("IEC_61850-8-1.NSD.2003A4.Light/ApplicableServiceNS.AppNS"))?;
    let app = Document::parse(&bytes, Role::Applicability, Limits::default(), &mut || {
        Ok(())
    })?;
    let binding = ServiceBinding {
        service: &service,
        applicability: &app,
        data: component(&data[1])?,
        primitives: &[MappingPrimitive::Octet6, MappingPrimitive::Octet16],
    };
    let set = NamespaceSet::resolve(&data, [binding], SetLimits::default(), &mut || Ok(()))?;
    for (name, octets) in [("PhyComAddrL2", "Octet6"), ("PhyComAddrUDP", "Octet16")] {
        let realization = set
            .service_definition(
                component(&service)?,
                Kind::ServiceTypeRealization,
                name,
                None,
            )
            .ok_or("missing actual realization")?;
        assert_eq!(realization.attribute("realize"), Some("PhyComAddr"));
        let address = realization
            .children()
            .find(|field| field.attribute("name") == Some("Addr"))
            .ok_or("missing actual address")?;
        assert_eq!(address.attribute("type"), Some(octets));
    }
    let enc = set
        .service_definition(component(&service)?, Kind::ServiceCdc, "ENC", None)
        .ok_or("missing actual ENC service")?;
    let operate = enc
        .children()
        .find(|field| field.attribute("name") == Some("Oper"))
        .ok_or("missing ENC Oper")?;
    assert_eq!(operate.attribute("underlyingTypeKind"), Some("ENUMERATED"));
    assert_eq!(operate.attribute("underlyingType"), None);
    assert!(matches!(
        NamespaceSet::resolve(
            &data,
            [ServiceBinding {
                primitives: &[],
                ..binding
            }],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    assert!(matches!(
        NamespaceSet::resolve(&data, [], SetLimits::default(), &mut || Ok(())),
        Err(Error::Unsupported { .. })
    ));
    Ok(())
}
