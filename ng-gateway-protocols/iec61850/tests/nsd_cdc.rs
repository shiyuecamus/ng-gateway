//! Complete CDC fields preserve original presence, FC, type and compact array obligations.

use ng_proto_iec61850::{
    nsd::{
        presence::{Assessment, RuleSet, Usage, Violation},
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Kind, Limits, Role,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::error::Error as StdError;

/// Original CDC obligations are parsed through the canonical namespace compiler.
fn original() -> Result<Document, Error> {
    let xml = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B" release="6"><Copyright><Notice>Synthetic CDC</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/><BasicType name="INT32"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/><FunctionalConstraint abbreviation="MX"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/><DataAttribute name="extra" type="INT32" fc="MX" presCond="O"/></CDC></CDCs></NS>"#;
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// Actual complete CDC children are instantiated by the canonical SCL compiler.
fn declaration(fields: &str) -> Result<ng_proto_iec61850::engineering::Model, Box<dyn StdError>> {
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="cdc-source"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="Ind" type="Sps"/></LNodeType><DOType id="Sps" cdc="SPS">{fields}</DOType></DataTypeTemplates></SCL>"#
    );
    Ok(SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}

#[test]
fn complete_cdc_presence_and_fc_type_array_conflicts_are_independent(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let scope = set.presence_scope(
        doc.definition(Kind::Cdc, "SPS", None).ok_or("CDC")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for (fields, conflict, missing) in [
        (
            r#"<DA name="stVal" fc="ST" bType="BOOLEAN"/>"#,
            false,
            false,
        ),
        (r#"<DA name="stVal" fc="ST" bType="INT32"/>"#, true, false),
        (r#"<DA name="stVal" fc="MX" bType="BOOLEAN"/>"#, true, false),
        (
            r#"<DA name="stVal" fc="ST" bType="BOOLEAN" count="2"/>"#,
            true,
            false,
        ),
        (r#"<DA name="extra" fc="MX" bType="INT32"/>"#, false, true),
    ] {
        let model = declaration(fields)?;
        let object = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0];
        let result = scope.assess_data_object(object, SetLimits::default(), &mut || Ok(()))?;
        assert_eq!(result.conflict, conflict);
        assert_eq!(result.attributes.len(), object.children.len());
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
    }
    Ok(())
}

#[test]
fn extra_fields_and_cumulative_authority_cannot_bypass_original_cdc(
) -> Result<(), Box<dyn StdError>> {
    let doc = original()?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let scope = set.presence_scope(
        doc.definition(Kind::Cdc, "SPS", None).ok_or("CDC")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let model = declaration(
        r#"<DA name="stVal" fc="ST" bType="BOOLEAN"/><DA name="Unknown" fc="ST" bType="BOOLEAN"/>"#,
    )?;
    assert!(matches!(
        scope.assess_data_object(
            &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0],
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    let model = declaration(r#"<DA name="stVal" fc="ST" bType="BOOLEAN"/>"#)?;
    let object = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0];
    let mut calls = 0;
    let result = scope.assess_data_object(object, SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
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
            scope.assess_data_object(object, limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut now = 0;
    assert!(matches!(
        scope.assess_data_object(object, SetLimits::default(), &mut || {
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
