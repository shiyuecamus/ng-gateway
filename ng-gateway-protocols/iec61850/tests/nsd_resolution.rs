//! Scoped namespace/type evidence must remain distinct from runtime admission.

use ng_proto_iec61850::nsd::{
    set::{Limits as SetLimits, NamespaceSet},
    Document, Error, Kind, Limits, Role,
};
use std::error::Error as StdError;

const BASE: &str = r#"<BasicTypes><BasicType name="BOOLEAN"/><BasicType name="INT32"/></BasicTypes>
<FunctionalConstraints><FunctionalConstraint abbreviation="ST"><ApplicableServices><DataSetMemberOf cb="GoCB"/></ApplicableServices></FunctionalConstraint></FunctionalConstraints>
<PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/></PresenceConditions>
<Enumerations><Enumeration name="State"><Literal name="" literalVal="0"/><Literal name="µ" literalVal="-6"/></Enumeration></Enumerations>"#;

/// Every synthetic original has its own exact coordinates and preserved documentary owner.
fn parse(id: &str, release: u8, dependency: &str, body: &str) -> Result<Document, Error> {
    let xml = format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" id="{id}" version="2007" revision="B" release="{release}">
        <Copyright><Notice>Synthetic test source</Notice><License uri="https://example.invalid/license" kind="Standard"/></Copyright>{dependency}{body}</NS>"#
    );
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// Document imports are separate from pinned component releases and unrelated global names.
#[test]
fn exact_import_coordinates_and_scoped_definitions_are_retained() -> Result<(), Box<dyn StdError>> {
    let namespaces = [
        parse("Base", 3, "", BASE)?,
        parse(
            "Model",
            2,
            r#"<DependsOn id="Base" version="2007" revision="B"/>"#,
            r#"<CDCs><CDC name="SPS"><DataAttribute name="stVal" fc="ST" type="BOOLEAN"/></CDC></CDCs>"#,
        )?,
        parse(
            "Unrelated",
            1,
            "",
            r#"<BasicTypes><BasicType name="Hidden"/></BasicTypes>"#,
        )?,
    ];
    let set = NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(()))?;
    let imported = set
        .definition(
            &namespaces[1]
                .identity()
                .component()
                .ok_or("missing component identity")?
                .namespace,
            Kind::BasicType,
            "BOOLEAN",
            None,
        )
        .ok_or("missing imported BOOLEAN")?;
    assert_eq!(
        &imported
            .component()
            .ok_or("missing imported component")?
            .namespace,
        &namespaces[0]
            .identity()
            .component()
            .ok_or("missing component identity")?
            .namespace
    );
    assert_eq!(
        namespaces[1]
            .identity()
            .data()
            .ok_or("missing data namespace")?
            .dependencies[0]
            .namespace,
        namespaces[0]
            .identity()
            .component()
            .ok_or("missing component identity")?
            .namespace
    );
    assert_eq!(
        imported
            .identity()
            .component()
            .ok_or("missing component identity")?
            .release,
        3
    );
    assert!(set
        .definition(
            &namespaces[1]
                .identity()
                .component()
                .ok_or("missing component identity")?
                .namespace,
            Kind::BasicType,
            "Hidden",
            None
        )
        .is_none());
    Ok(())
}

/// Wrong namespace coordinates and competing component pins deny without release selection.
#[test]
fn namespace_dependencies_and_competing_component_pins_have_distinct_identity(
) -> Result<(), Box<dyn StdError>> {
    for dependency in [
        r#"<DependsOn id="Missing" version="2007" revision="B"/>"#,
        r#"<DependsOn id="Base" version="2007" revision="A"/>"#,
        r#"<DependsOn id="Base" version="2008" revision="B"/>"#,
    ] {
        let namespaces = [
            parse("Base", 3, "", BASE)?,
            parse("Model", 1, dependency, "")?,
        ];
        assert!(matches!(
            NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(())),
            Err(Error::Dependency { .. })
        ));
    }
    for dependency in [
        r#"<DependsOn id="Base" version="2007" revision="B" release="3"/>"#,
        r#"<DependsOn id="Base" version="2007" revision="B" publicationStage="CDV"/>"#,
    ] {
        assert!(matches!(
            parse("Model", 1, dependency, ""),
            Err(Error::Unsupported { .. })
        ));
    }
    let competing = [parse("Base", 1, "", "")?, parse("Base", 3, "", "")?];
    assert!(matches!(
        NamespaceSet::resolve(&competing, [], SetLimits::default(), &mut || Ok(())),
        Err(Error::Dependency { .. })
    ));
    let cycle = [
        parse(
            "A",
            1,
            r#"<DependsOn id="B" version="2007" revision="B"/>"#,
            "",
        )?,
        parse(
            "B",
            1,
            r#"<DependsOn id="A" version="2007" revision="B"/>"#,
            "",
        )?,
    ];
    assert!(matches!(
        NamespaceSet::resolve(&cycle, [], SetLimits::default(), &mut || Ok(())),
        Err(Error::Dependency { .. })
    ));
    Ok(())
}

/// A named import cannot be overwritten; only an explicit concrete LN extension has a base.
#[test]
fn imported_redefinition_and_explicit_ln_extension_have_distinct_semantics(
) -> Result<(), Box<dyn StdError>> {
    let dependency = r#"<DependsOn id="Base" version="2007" revision="B"/>"#;
    for body in [
        r#"<BasicTypes><BasicType name="BOOLEAN"/></BasicTypes>"#,
        r#"<Enumerations><Enumeration name="State"/></Enumerations>"#,
        r#"<LNClasses><LNClass name="GGIO"/></LNClasses>"#,
        r#"<LNClasses><LNClass name="XCBR" isExtension="true"/></LNClasses>"#,
    ] {
        let namespaces = [
            parse(
                "Base",
                1,
                "",
                &format!("{BASE}<LNClasses><LNClass name=\"GGIO\"/></LNClasses>"),
            )?,
            parse("Model", 1, dependency, body)?,
        ];
        assert!(matches!(
            NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(())),
            Err(Error::Reference { .. })
        ));
    }
    let namespaces = [
        parse(
            "Base",
            1,
            "",
            r#"<LNClasses><LNClass name="GGIO"/></LNClasses>"#,
        )?,
        parse(
            "Model",
            1,
            dependency,
            r#"<LNClasses><LNClass name="GGIO" isExtension="true"/></LNClasses>"#,
        )?,
    ];
    let set = NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(()))?;
    assert_eq!(
        set.definition(
            &namespaces[1]
                .identity()
                .component()
                .ok_or("missing component identity")?
                .namespace,
            Kind::LnClass,
            "GGIO",
            None
        )
        .ok_or("missing extension")?
        .component()
        .ok_or("missing extension component")?
        .namespace,
        namespaces[1]
            .identity()
            .component()
            .ok_or("missing component identity")?
            .namespace
    );
    Ok(())
}

/// Type category, FC, condition and array sibling relationships each require exact evidence.
#[test]
fn complete_reference_categories_and_array_siblings_are_checked() -> Result<(), Box<dyn StdError>> {
    for field in [
        r#"<DataAttribute name="stVal" fc="MX" type="BOOLEAN"/>"#,
        r#"<DataAttribute name="stVal" fc="ST" type="BOOLEAN" typeKind="CONSTRUCTED"/>"#,
        r#"<DataAttribute name="stVal" fc="ST" type="BOOLEAN" presCond="Unknown"/>"#,
        r#"<DataAttribute name="stVal" fc="ST" type="BOOLEAN" isArray="true" sizeAttribute="missing"/>"#,
        r#"<SubDataObject name="nested" type="Absent"/>"#,
    ] {
        let namespace = parse(
            "Model",
            1,
            "",
            &format!("{BASE}<CDCs><CDC name=\"SPS\">{field}</CDC></CDCs>"),
        )?;
        assert!(matches!(
            NamespaceSet::resolve(&[namespace], [], SetLimits::default(), &mut || Ok(())),
            Err(Error::Reference { .. })
        ));
    }
    let namespace = parse(
        "Model",
        1,
        "",
        &format!(
            r#"{BASE}<CDCs><CDC name="SPS"><DataAttribute name="values" fc="ST" type="INT32" isArray="true" sizeAttribute="count"/><DataAttribute name="count" fc="ST" type="INT32"/></CDC></CDCs>"#
        ),
    )?;
    NamespaceSet::resolve(&[namespace], [], SetLimits::default(), &mut || Ok(()))?;
    Ok(())
}

/// Empty/Unicode enum labels remain valid; equal signed ordinals and CDC child names deny.
#[test]
fn literal_and_cross_kind_member_ambiguity_is_rejected() -> Result<(), Box<dyn StdError>> {
    let namespace = parse("Base", 1, "", BASE)?;
    let enumeration = namespace
        .definition(Kind::Enumeration, "State", None)
        .ok_or("missing enum")?;
    assert!(enumeration
        .children()
        .any(|literal| literal.attribute("name") == Some("µ")));
    assert!(enumeration
        .children()
        .any(|literal| literal.attribute("name") == Some("")));
    for body in [
        r#"<Enumerations><Enumeration name="State"><Literal name="one" literalVal="1"/><Literal name="other" literalVal="+01"/></Enumeration></Enumerations>"#,
        r#"<CDCs><CDC name="SPS"><SubDataObject name="same" type="SPS"/><DataAttribute name="same" fc="ST" type="BOOLEAN"/></CDC></CDCs>"#,
    ] {
        assert!(matches!(
            parse("Bad", 1, "", body),
            Err(Error::Duplicate { .. })
        ));
    }
    Ok(())
}

/// Recursion across constructed, CDC and LN definitions is rejected without expanding trees.
#[test]
fn recursive_types_cdcs_and_ln_bases_are_rejected() -> Result<(), Box<dyn StdError>> {
    for body in [
        r#"<ConstructedAttributes><ConstructedAttribute name="A"><SubDataAttribute name="b" type="B" typeKind="CONSTRUCTED"/></ConstructedAttribute><ConstructedAttribute name="B"><SubDataAttribute name="a" type="A" typeKind="CONSTRUCTED"/></ConstructedAttribute></ConstructedAttributes>"#,
        r#"<CDCs><CDC name="A"><SubDataObject name="b" type="B"/></CDC><CDC name="B"><SubDataObject name="a" type="A"/></CDC></CDCs>"#,
        r#"<LNClasses><AbstractLNClass name="A" base="B"/><AbstractLNClass name="B" base="A"/></LNClasses>"#,
    ] {
        let namespace = parse("Model", 1, "", &format!("{BASE}{body}"))?;
        assert!(matches!(
            NamespaceSet::resolve(&[namespace], [], SetLimits::default(), &mut || Ok(())),
            Err(Error::Reference {
                reason: "recursive enumeration, constructed type, CDC or LN inheritance",
                ..
            })
        ));
    }
    Ok(())
}

/// Enumeration inheritance uses its exact imported category and preserves original literals.
#[test]
fn enumeration_inheritance_resolves_only_pinned_original_scopes() -> Result<(), Box<dyn StdError>> {
    let namespaces = [
        parse(
            "Base",
            3,
            "",
            r#"<Enumerations><Enumeration name="State" titleID="StateTitle"><Literal name="" literalVal="0"/><Literal name="µ" literalVal="-6"/></Enumeration></Enumerations>"#,
        )?,
        parse(
            "Model",
            1,
            r#"<DependsOn id="Base" version="2007" revision="B"/>"#,
            r#"<Enumerations><Enumeration name="Derived" titleID="DerivedTitle" inheritedFrom="State"><Literal name="new" literalVal="2"/></Enumeration></Enumerations>"#,
        )?,
    ];
    let set = NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(()))?;
    let derived = set
        .definition(
            &namespaces[1]
                .identity()
                .component()
                .ok_or("missing component identity")?
                .namespace,
            Kind::Enumeration,
            "Derived",
            None,
        )
        .ok_or("missing derived enumeration")?;
    assert_eq!(derived.attribute("inheritedFrom"), Some("State"));
    assert_eq!(derived.children().count(), 1);
    let base = set
        .definition(
            &namespaces[1]
                .identity()
                .component()
                .ok_or("missing component identity")?
                .namespace,
            Kind::Enumeration,
            "State",
            None,
        )
        .ok_or("missing original base enumeration")?;
    assert_eq!(
        base.identity()
            .component()
            .ok_or("missing component identity")?
            .release,
        3
    );
    assert_eq!(base.children().count(), 2);
    assert_eq!(
        base.children()
            .nth(1)
            .ok_or("missing original label")?
            .attribute("name"),
        Some("µ")
    );
    Ok(())
}

/// XSD-valid inheritance still needs a present enum in the owner's explicit import chain.
#[test]
fn missing_wrong_category_and_unimported_enumeration_bases_are_rejected(
) -> Result<(), Box<dyn StdError>> {
    for body in [
        r#"<Enumerations><Enumeration name="Derived" titleID="DerivedTitle" inheritedFrom="MissingEnum"><Literal name="new" literalVal="2"/></Enumeration></Enumerations>"#,
        r#"<BasicTypes><BasicType name="WrongCategory"/></BasicTypes><Enumerations><Enumeration name="Derived" titleID="DerivedTitle" inheritedFrom="WrongCategory"><Literal name="new" literalVal="2"/></Enumeration></Enumerations>"#,
        r#"<Enumerations><Enumeration name="Derived" titleID="DerivedTitle" inheritedFrom="HiddenEnum"><Literal name="new" literalVal="2"/></Enumeration></Enumerations>"#,
    ] {
        let namespaces = [
            parse("Model", 1, "", body)?,
            parse(
                "Unrelated",
                1,
                "",
                r#"<Enumerations><Enumeration name="HiddenEnum" titleID="HiddenTitle"><Literal name="hidden" literalVal="0"/></Enumeration></Enumerations>"#,
            )?,
        ];
        assert!(matches!(
            NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(())),
            Err(Error::Reference { .. })
        ));
    }
    Ok(())
}

/// Inherited enum paths share the same iterative cycle/depth and final cancellation budget.
#[test]
fn enumeration_inheritance_cycles_shared_tails_and_cancellation_are_bounded(
) -> Result<(), Box<dyn StdError>> {
    for body in [
        r#"<Enumerations><Enumeration name="A" titleID="ATitle" inheritedFrom="A"><Literal name="a" literalVal="0"/></Enumeration></Enumerations>"#,
        r#"<Enumerations><Enumeration name="A" titleID="ATitle" inheritedFrom="B"><Literal name="a" literalVal="0"/></Enumeration><Enumeration name="B" titleID="BTitle" inheritedFrom="A"><Literal name="b" literalVal="1"/></Enumeration></Enumerations>"#,
    ] {
        let namespace = parse("Model", 1, "", body)?;
        assert!(matches!(
            NamespaceSet::resolve([&namespace], [], SetLimits::default(), &mut || Ok(())),
            Err(Error::Reference {
                reason: "recursive enumeration, constructed type, CDC or LN inheritance",
                ..
            })
        ));
    }
    let namespace = parse(
        "Model",
        1,
        "",
        r#"<Enumerations><Enumeration name="AEnd" titleID="EndTitle"><Literal name="end" literalVal="0"/></Enumeration><Enumeration name="BMiddle" titleID="MiddleTitle" inheritedFrom="AEnd"><Literal name="middle" literalVal="1"/></Enumeration><Enumeration name="ZBegin" titleID="BeginTitle" inheritedFrom="BMiddle"><Literal name="begin" literalVal="2"/></Enumeration></Enumerations>"#,
    )?;
    assert!(matches!(
        NamespaceSet::resolve(
            [&namespace],
            [],
            SetLimits {
                max_depth: 2,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity {
            resource: "definition path depth",
            ..
        })
    ));
    let mut calls = 0;
    NamespaceSet::resolve([&namespace], [], SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    let mut remaining = calls;
    assert!(matches!(
        NamespaceSet::resolve([&namespace], [], SetLimits::default(), &mut || {
            remaining -= 1;
            if remaining == 0 {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    Ok(())
}

/// Previously visited shared tails still contribute to the longest admitted reference path.
#[test]
fn shared_dag_depth_and_complete_storage_work_and_cancellation_are_bounded(
) -> Result<(), Box<dyn StdError>> {
    let namespace = parse(
        "Model",
        1,
        "",
        &format!(
            r#"{BASE}<ConstructedAttributes><ConstructedAttribute name="C"><SubDataAttribute name="value" type="BOOLEAN"/></ConstructedAttribute><ConstructedAttribute name="B"><SubDataAttribute name="c" type="C" typeKind="CONSTRUCTED"/></ConstructedAttribute><ConstructedAttribute name="A"><SubDataAttribute name="b" type="B" typeKind="CONSTRUCTED"/></ConstructedAttribute></ConstructedAttributes>"#
        ),
    )?;
    let namespaces = [namespace];
    let admitted = NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(()))?;
    for limits in [
        SetLimits {
            max_depth: 2,
            ..SetLimits::default()
        },
        SetLimits {
            max_work: 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: admitted.reserved_bytes() - 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            NamespaceSet::resolve(&namespaces, [], limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut calls = 0;
    NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    let mut remaining = calls;
    assert!(matches!(
        NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || {
            remaining -= 1;
            if remaining == 0 {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    Ok(())
}

/// CDC-owned open types stay open; exact DO specialization proves the enumeration category.
#[test]
fn parameterized_cdcs_preserve_open_facts_and_validate_specialization(
) -> Result<(), Box<dyn StdError>> {
    let cdc = r#"<CDCs><CDC name="ENS" enumParameterized="true"><DataAttribute name="stVal" fc="ST" typeKind="ENUMERATED"/></CDC></CDCs>"#;
    for object in [
        r#"<DataObject name="State" type="ENS"/>"#,
        r#"<DataObject name="State" type="ENS" underlyingType="State"/>"#,
        r#"<DataObject name="State" type="ENS" underlyingType="EnumDA"/>"#,
    ] {
        let namespace = parse(
            "Model",
            1,
            "",
            &format!(
                r#"{BASE}{cdc}<LNClasses><LNClass name="GGIO">{object}</LNClass></LNClasses>"#
            ),
        )?;
        NamespaceSet::resolve(&[namespace], [], SetLimits::default(), &mut || Ok(()))?;
    }
    let namespace = parse(
        "Model",
        1,
        "",
        &format!(
            r#"{BASE}{cdc}<LNClasses><LNClass name="GGIO"><DataObject name="State" type="ENS" underlyingType="BOOLEAN" underlyingTypeKind="BASIC"/></LNClass></LNClasses>"#
        ),
    )?;
    assert!(matches!(
        NamespaceSet::resolve(&[namespace], [], SetLimits::default(), &mut || Ok(())),
        Err(Error::Reference { .. })
    ));
    let cdc = r#"<CDCs><CDC name="CTS" typeKindParameterized="true"><DataAttribute name="ctlVal" fc="ST" typeKind="undefined"/></CDC></CDCs>"#;
    let namespace = parse(
        "Tracking",
        4,
        "",
        &format!(
            r#"{BASE}{cdc}<LNClasses><LNClass name="LTRK"><DataObject name="EncTrk" type="CTS" underlyingTypeKind="ENUMERATED"/></LNClass></LNClasses>"#
        ),
    )?;
    let namespaces = [namespace];
    let set = NamespaceSet::resolve(&namespaces, [], SetLimits::default(), &mut || Ok(()))?;
    let tracking = set
        .definition(
            &namespaces[0]
                .identity()
                .component()
                .ok_or("missing component identity")?
                .namespace,
            Kind::LnClass,
            "LTRK",
            None,
        )
        .ok_or("missing tracking class")?;
    let slot = tracking.children().next().ok_or("missing tracking slot")?;
    assert_eq!(slot.attribute("underlyingTypeKind"), Some("ENUMERATED"));
    assert_eq!(slot.attribute("underlyingType"), None);
    Ok(())
}

/// A separate control enum must never reuse the status enum qualification implicitly.
#[test]
fn b5_distinct_control_type_is_retained_and_requires_independent_qualification(
) -> Result<(), Box<dyn StdError>> {
    let base = BASE.replace("</Enumerations>", r#"<Enumeration name="ControlState"><Literal name="operate" literalVal="1"/></Enumeration></Enumerations>"#);
    let original = format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="5" id="Control" version="2007" revision="B">
    {base}<CDCs><CDC name="ENC" enumParameterized="true"><DataAttribute name="stVal" fc="ST" typeKind="ENUMERATED"/><ServiceParameter name="ctlVal" typeKind="ENUMERATED"/></CDC></CDCs>
    <LNClasses><LNClass name="GGIO"><DataObject name="Control" type="ENC" underlyingType="State" underlyingControlType="ControlState"/></LNClass></LNClasses></NS>"#
    );
    let parsed = Document::parse(
        original.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let logical_node = parsed
        .definition(Kind::LnClass, "GGIO", None)
        .ok_or("missing LN")?;
    let field = logical_node.children().next().ok_or("missing control DO")?;
    assert_eq!(field.attribute("underlyingType"), Some("State"));
    assert_eq!(
        field.attribute("underlyingControlType"),
        Some("ControlState")
    );
    NamespaceSet::resolve([&parsed], [], SetLimits::default(), &mut || Ok(()))?;
    for changed in [
        original.replace(
            "underlyingControlType=\"ControlState\"",
            "underlyingControlType=\"MissingControl\"",
        ),
        original.replace(
            "underlyingControlType=\"ControlState\"",
            "underlyingControlType=\"BOOLEAN\"",
        ),
        original.replace(
            "ServiceParameter name=\"ctlVal\"",
            "ServiceParameter name=\"other\"",
        ),
        original.replace(
            "ServiceParameter name=\"ctlVal\"",
            "ServiceParameter name=\"ctlVal\" type=\"State\"",
        ),
    ] {
        let parsed = Document::parse(
            changed.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(
            NamespaceSet::resolve([&parsed], [], SetLimits::default(), &mut || Ok(())),
            Err(Error::Reference { .. })
        ));
    }
    Ok(())
}
