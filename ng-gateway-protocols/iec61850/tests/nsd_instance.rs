//! Actual declared LN membership cannot silently select a numbered prefix or lose mandatory originals.

use ng_proto_iec61850::{
    engineering::Model,
    nsd::{
        presence::{Assessment, RuleSet, Usage, Violation},
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Kind, Limits, Role,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::error::Error as StdError;

/// The original rules and members use the canonical bounded NSD compiler.
fn original(members: &str) -> Result<Document, Error> {
    let xml = format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B" release="6"><Copyright><Notice>Synthetic instance source</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/><PresenceCondition name="Omulti"/><PresenceCondition name="Mmulti"/><PresenceCondition name="AtMostOne"/><PresenceCondition name="MOln0"/><PresenceCondition name="MOrootLD"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC></CDCs><LNClasses><LNClass name="GGIO">{members}</LNClass></LNClasses></NS>"#
    );
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// Full LN objects come from actual SCL templates; no manufactured observation subset is passed.
fn declaration(objects: &str, cdc: &str) -> Result<Model, Box<dyn StdError>> {
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="instance-source"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="Dummy" type="Sps"/></LNodeType><LNodeType id="Gio" lnClass="GGIO">{objects}</LNodeType><DOType id="Sps" cdc="{cdc}"><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType></DataTypeTemplates></SCL>"#
    );
    Ok(SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}

#[test]
fn actual_numbered_objects_missing_members_and_cdc_conflicts_are_distinct(
) -> Result<(), Box<dyn StdError>> {
    let doc = original(
        r#"<DataObject name="Health" type="SPS"/><DataObject name="Ind" type="SPS" presCond="Omulti"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let scope = set.presence_scope(
        doc.definition(Kind::LnClass, "GGIO", None).ok_or("class")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for (objects, cdc, missing, conflict) in [
        (
            r#"<DO name="Health" type="Sps"/><DO name="Ind7" type="Sps"/><DO name="Ind2" type="Sps"/>"#,
            "SPS",
            false,
            false,
        ),
        (r#"<DO name="Ind2" type="Sps"/>"#, "SPS", true, false),
        (r#"<DO name="Health" type="Sps"/>"#, "INS", false, true),
    ] {
        let model = declaration(objects, cdc)?;
        let node = model.servers()[0].logical_devices[0]
            .node("GGIO1")
            .ok_or("LN")?;
        let result = scope.assess_declaration(node, SetLimits::default(), &mut || Ok(()))?;
        assert_eq!(result.cdc_conflict, conflict);
        if missing {
            assert!(matches!(
                result.presence,
                Assessment::Violated {
                    violation: Violation::Missing,
                    ..
                }
            ));
        } else {
            assert!(matches!(result.presence, Assessment::Satisfied));
        }
        assert_eq!(result.members.len(), node.objects.len());
        assert!(result
            .members
            .iter()
            .all(|member| member.object.name.as_ref() == "Health" || member.number.is_some()));
    }
    Ok(())
}

#[test]
fn positive_numbering_and_all_candidate_matching_deny_ambiguous_prefixes(
) -> Result<(), Box<dyn StdError>> {
    for (members, objects, duplicate) in [
        (
            r#"<DataObject name="Ind" type="SPS" presCond="Omulti"/>"#,
            r#"<DO name="Ind" type="Sps"/>"#,
            false,
        ),
        (
            r#"<DataObject name="Ind" type="SPS" presCond="Omulti"/>"#,
            r#"<DO name="Ind0" type="Sps"/>"#,
            false,
        ),
        (
            r#"<DataObject name="Ind" type="SPS" presCond="Omulti"/>"#,
            r#"<DO name="Ind1" type="Sps"/><DO name="Ind01" type="Sps"/>"#,
            false,
        ),
        (
            r#"<DataObject name="Ind" type="SPS" presCond="Omulti"/><DataObject name="Ind1" type="SPS" presCond="Omulti"/>"#,
            r#"<DO name="Ind11" type="Sps"/>"#,
            true,
        ),
    ] {
        let doc = original(members)?;
        let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
        let scope = set.presence_scope(
            doc.definition(Kind::LnClass, "GGIO", None).ok_or("class")?,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let model = declaration(objects, "SPS")?;
        let node = model.servers()[0].logical_devices[0]
            .node("GGIO1")
            .ok_or("LN")?;
        if duplicate {
            assert!(matches!(
                scope.assess_declaration(node, SetLimits::default(), &mut || Ok(())),
                Err(Error::Duplicate { .. })
            ));
        } else {
            assert!(matches!(
                scope
                    .assess_declaration(node, SetLimits::default(), &mut || Ok(()))?
                    .presence,
                Assessment::Violated {
                    violation: Violation::Numbering,
                    ..
                }
            ));
        }
    }
    Ok(())
}

#[test]
fn complete_group_and_context_assessment_cannot_use_only_selected_members(
) -> Result<(), Box<dyn StdError>> {
    let doc = original(
        r#"<DataObject name="One" type="SPS" presCond="AtMostOne"/><DataObject name="Two" type="SPS" presCond="AtMostOne"/><DataObject name="Local" type="SPS" presCond="MOln0"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let scope = set.presence_scope(
        doc.definition(Kind::LnClass, "GGIO", None).ok_or("class")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let model = declaration(
        r#"<DO name="One" type="Sps"/><DO name="Two" type="Sps"/>"#,
        "SPS",
    )?;
    let node = model.servers()[0].logical_devices[0]
        .node("GGIO1")
        .ok_or("LN")?;
    assert!(matches!(
        scope
            .assess_declaration(node, SetLimits::default(), &mut || Ok(()))?
            .presence,
        Assessment::Violated {
            violation: Violation::Group,
            ..
        }
    ));
    Ok(())
}

/// The independently selected derived-statistical column supplies the predicate identity.
#[test]
fn derived_statistical_predicate_uses_its_selected_source_column() -> Result<(), Box<dyn StdError>>
{
    let doc = original(r#"<DataObject name="Local" type="SPS" presCond="O" dsPresCond="MOln0"/>"#)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let scope = set.presence_scope(
        doc.definition(Kind::LnClass, "GGIO", None).ok_or("class")?,
        Usage::DerivedStatistics,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let model = declaration(r#"<DO name="Local" type="Sps"/>"#, "SPS")?;
    let node = model.servers()[0].logical_devices[0]
        .node("GGIO1")
        .ok_or("LN")?;
    assert!(matches!(
        scope
            .assess_declaration(node, SetLimits::default(), &mut || Ok(()))?
            .presence,
        Assessment::Satisfied
    ));

    Ok(())
}

/// A declaration cannot establish actual LD hierarchy/service context merely by providing a DO.
#[test]
fn unproven_context_remains_indeterminate_for_a_complete_declared_ln(
) -> Result<(), Box<dyn StdError>> {
    let doc = original(r#"<DataObject name="Local" type="SPS" presCond="MOrootLD"/>"#)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let scope = set.presence_scope(
        doc.definition(Kind::LnClass, "GGIO", None).ok_or("class")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let model = declaration(r#"<DO name="Local" type="Sps"/>"#, "SPS")?;
    let node = model.servers()[0].logical_devices[0]
        .node("GGIO1")
        .ok_or("LN")?;
    let result = scope.assess_declaration(node, SetLimits::default(), &mut || Ok(()))?;
    assert!(matches!(result.presence, Assessment::Indeterminate));
    assert!(result.unresolved);
    assert!(!result.cdc_conflict);
    Ok(())
}

#[test]
fn cumulative_construction_work_bytes_and_final_authority_cover_actual_instance(
) -> Result<(), Box<dyn StdError>> {
    let doc = original(r#"<DataObject name="Ind" type="SPS" presCond="Mmulti"/>"#)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let scope = set.presence_scope(
        doc.definition(Kind::LnClass, "GGIO", None).ok_or("class")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let model = declaration(
        r#"<DO name="Ind1" type="Sps"/><DO name="Ind7" type="Sps"/>"#,
        "SPS",
    )?;
    let node = model.servers()[0].logical_devices[0]
        .node("GGIO1")
        .ok_or("LN")?;
    let mut calls = 0;
    let result = scope.assess_declaration(node, SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    assert!(matches!(result.presence, Assessment::Satisfied));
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
            scope.assess_declaration(node, limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut now = 0;
    assert!(matches!(
        scope.assess_declaration(node, SetLimits::default(), &mut || {
            now += 1;
            if now == calls {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    Ok(())
}
