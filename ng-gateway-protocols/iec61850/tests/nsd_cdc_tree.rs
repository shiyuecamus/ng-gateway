//! Whole CDC trees retain SDO, enum and constructed evidence without replenishing budgets.

use ng_proto_iec61850::{
    nsd::{
        presence::RuleSet,
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Kind, Limits, Role,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::error::Error as StdError;

/// Whole original types share one canonical namespace and original rule owner.
fn original() -> Result<Document, Error> {
    let xml = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B"><Copyright><Notice>Synthetic whole CDC</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions><Enumerations><Enumeration name="State" titleID="state"><Literal name="Ok" literalVal="1"/><Literal name="Warning" literalVal="2"/></Enumeration></Enumerations><ConstructedAttributes><ConstructedAttribute name="Compound"><SubDataAttribute name="flag" type="BOOLEAN"/></ConstructedAttribute></ConstructedAttributes><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC><CDC name="Composite"><SubDataObject name="Child" type="SPS"/><DataAttribute name="state" type="State" typeKind="ENUMERATED" fc="ST"/><DataAttribute name="data" type="Compound" typeKind="CONSTRUCTED" fc="ST"/></CDC></CDCs></NS>"#;
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// Local SCL names differ from originals while complete type values are retained.
fn declaration(
    label: &str,
    child_fields: &str,
) -> Result<ng_proto_iec61850::engineering::Model, Box<dyn StdError>> {
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="whole-cdc-source"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="Composite" type="PrivateComposite"/></LNodeType><DOType id="PrivateComposite" cdc="Composite"><SDO name="Child" type="PrivateSps"/><DA name="state" fc="ST" bType="Enum" type="PrivateState"/><DA name="data" fc="ST" bType="Struct" type="PrivateCompound"/></DOType><DOType id="PrivateSps" cdc="SPS">{child_fields}</DOType><DAType id="PrivateCompound"><BDA name="flag" bType="BOOLEAN"/></DAType><EnumType id="PrivateState"><EnumVal ord="1">{label}</EnumVal></EnumType></DataTypeTemplates></SCL>"#
    );
    Ok(SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}

#[test]
fn joined_cdc_tree_retains_every_container_and_semantic_type_result(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration("Ok", r#"<DA name="stVal" fc="ST" bType="BOOLEAN"/>"#)?;
    let object = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0];
    let result = set.assess_cdc_tree(
        doc.definition(Kind::Cdc, "Composite", None).ok_or("CDC")?,
        object,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(result.containers.len(), 2);
    assert_eq!(result.structures.len(), 1);
    assert_eq!(result.enumerations.len(), 1);
    assert!(!result.conflict);
    assert!(!result.unresolved);
    assert!(result.containers.iter().any(
        |container| container.depth == 2 && container.original.attribute("name") == Some("SPS")
    ));
    Ok(())
}

#[test]
fn descendant_missing_members_and_enum_conflicts_reach_whole_result(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let original = doc.definition(Kind::Cdc, "Composite", None).ok_or("CDC")?;
    for (label, fields) in [
        ("Alarm", r#"<DA name="stVal" fc="ST" bType="BOOLEAN"/>"#),
        ("Ok", ""),
    ] {
        let model = declaration(label, fields)?;
        let object = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0];
        let result = set.assess_cdc_tree(
            original,
            object,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(result.conflict);
        if label == "Alarm" {
            assert!(result.containers[0].assessment.conflict);
        }
    }
    Ok(())
}

#[test]
fn all_joined_stages_share_cumulative_depth_work_bytes_and_last_cancellation(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let original = doc.definition(Kind::Cdc, "Composite", None).ok_or("CDC")?;
    let model = declaration("Ok", r#"<DA name="stVal" fc="ST" bType="BOOLEAN"/>"#)?;
    let object = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0];
    let mut calls = 0;
    let result = set.assess_cdc_tree(
        original,
        object,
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
            set.assess_cdc_tree(
                original,
                object,
                RuleSet::Tr9010Edition1,
                limits,
                &mut || Ok(())
            ),
            Err(Error::Capacity { .. })
        ));
    }
    let mut now = 0;
    assert!(matches!(
        set.assess_cdc_tree(
            original,
            object,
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
