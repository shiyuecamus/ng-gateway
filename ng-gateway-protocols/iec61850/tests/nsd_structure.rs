//! Constructed declarations preserve every original descendant under one cumulative budget.

use ng_proto_iec61850::{
    nsd::{
        instance::EnumerationRelationship,
        presence::RuleSet,
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Kind, Limits, Role,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::error::Error as StdError;

/// Two real original constructed definitions and one enum are parsed into the canonical graph.
fn original() -> Result<Document, Error> {
    let xml = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B"><Copyright><Notice>Synthetic structure</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/><BasicType name="INT32"/></BasicTypes><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/></PresenceConditions><Enumerations><Enumeration name="State" titleID="state"><Literal name="Ok" literalVal="1"/><Literal name="Warning" literalVal="2"/></Enumeration></Enumerations><ConstructedAttributes><ConstructedAttribute name="Inner"><SubDataAttribute name="number" type="INT32"/></ConstructedAttribute><ConstructedAttribute name="Compound"><SubDataAttribute name="flag" type="BOOLEAN"/><SubDataAttribute name="inner" type="Inner" typeKind="CONSTRUCTED"/><SubDataAttribute name="state" type="State" typeKind="ENUMERATED"/></ConstructedAttribute></ConstructedAttributes></NS>"#;
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// Local SCL type IDs differ deliberately; complete children are instantiated without mocks.
fn declaration(
    inner: &str,
    values: &str,
) -> Result<ng_proto_iec61850::engineering::Model, Box<dyn StdError>> {
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="structure-source"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="Ind" type="Sps"/></LNodeType><DOType id="Sps" cdc="SPS"><DA name="data" fc="ST" bType="Struct" type="PrivateCompound"/></DOType><DAType id="PrivateCompound"><BDA name="flag" bType="BOOLEAN"/><BDA name="inner" bType="Struct" type="PrivateInner"/><BDA name="state" bType="Enum" type="PrivateState"/></DAType><DAType id="PrivateInner">{inner}</DAType><EnumType id="PrivateState">{values}</EnumType></DataTypeTemplates></SCL>"#
    );
    Ok(SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}

#[test]
fn full_nested_fields_and_private_enum_subset_keep_original_owners() -> Result<(), Box<dyn StdError>>
{
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration(
        r#"<BDA name="number" bType="INT32"/>"#,
        r#"<EnumVal ord="1">Ok</EnumVal>"#,
    )?;
    let node = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0].children[0];
    let result = set.assess_structure(
        doc.definition(Kind::ConstructedAttribute, "Compound", None)
            .ok_or("original")?,
        node,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(result.fields.len(), 4);
    assert_eq!(result.presence.len(), 2);
    assert!(!result.conflict);
    assert!(!result.unresolved);
    assert!(result
        .fields
        .iter()
        .any(|field| field.depth == 2 && field.original.attribute("name") == Some("number")));
    assert_eq!(
        result.enumerations[0].relationship,
        EnumerationRelationship::CompatibleSubset
    );
    assert_eq!(result.enumerations[0].local_type_id, "PrivateState");
    assert!(result
        .fields
        .iter()
        .all(|field| field.functional_constraint_agreement == Some(true)));
    Ok(())
}

#[test]
fn descendant_primitive_missing_and_extra_fields_are_checked() -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let original = doc
        .definition(Kind::ConstructedAttribute, "Compound", None)
        .ok_or("original")?;
    for inner in [r#"<BDA name="number" bType="BOOLEAN"/>"#, ""] {
        let model = declaration(inner, r#"<EnumVal ord="1">Ok</EnumVal>"#)?;
        let node = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0].children[0];
        assert!(
            set.assess_structure(
                original,
                node,
                RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || Ok(())
            )?
            .conflict
        );
    }
    let model = declaration(
        r#"<BDA name="number" bType="INT32"/><BDA name="extra" bType="BOOLEAN"/>"#,
        r#"<EnumVal ord="1">Ok</EnumVal>"#,
    )?;
    let node = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0].children[0];
    assert!(matches!(
        set.assess_structure(
            original,
            node,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    Ok(())
}

#[test]
fn recursive_results_work_depth_bytes_and_last_checkpoint_share_one_budget(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let original = doc
        .definition(Kind::ConstructedAttribute, "Compound", None)
        .ok_or("original")?;
    let model = declaration(
        r#"<BDA name="number" bType="INT32"/>"#,
        r#"<EnumVal ord="1">Ok</EnumVal>"#,
    )?;
    let node = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0].children[0];
    let mut calls = 0;
    let result = set.assess_structure(
        original,
        node,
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
        SetLimits {
            max_depth: 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.assess_structure(original, node, RuleSet::Tr9010Edition1, limits, &mut || Ok(
                ()
            )),
            Err(Error::Capacity { .. })
        ));
    }
    let mut now = 0;
    assert!(matches!(
        set.assess_structure(
            original,
            node,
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
