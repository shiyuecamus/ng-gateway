//! Enumeration semantics follow original ordinal/label values, not SCL-local IDs or first overrides.

use ng_proto_iec61850::{
    nsd::{
        instance::EnumerationRelationship,
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Kind, Limits, Role,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::error::Error as StdError;

/// Field references retain actual enum/constructed owners rather than SCL-local identifiers.
#[test]
fn actual_attribute_type_reference_keeps_original_scope_and_final_authority(
) -> Result<(), Box<dyn StdError>> {
    let xml = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Test" version="2007" revision="B"><Copyright><Notice>Synthetic field types</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions><Enumerations><Enumeration name="State" titleID="state"><Literal name="Ok" literalVal="1"/></Enumeration></Enumerations><ConstructedAttributes><ConstructedAttribute name="Compound"><SubDataAttribute name="flag" type="BOOLEAN"/></ConstructedAttribute></ConstructedAttributes><CDCs><CDC name="ENS"><DataAttribute name="stVal" type="State" typeKind="ENUMERATED" fc="ST"/><DataAttribute name="compound" type="Compound" typeKind="CONSTRUCTED" fc="ST"/></CDC></CDCs></NS>"#;
    let doc = Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let fields: Vec<_> = doc
        .definition(Kind::Cdc, "ENS", None)
        .ok_or("CDC")?
        .children()
        .collect();
    for (field, expected) in fields
        .iter()
        .zip([Kind::Enumeration, Kind::ConstructedAttribute])
    {
        let mut calls = 0;
        let target = set
            .field_type(*field, SetLimits::default(), &mut || {
                calls += 1;
                Ok(())
            })?
            .ok_or("type target")?;
        assert_eq!(target.kind(), expected);
        assert_eq!(target.component(), doc.identity().component());
        let mut now = 0;
        assert!(matches!(
            set.field_type(*field, SetLimits::default(), &mut || {
                now += 1;
                if now == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            set.field_type(
                *field,
                SetLimits {
                    max_bytes: set.reserved_bytes(),
                    ..SetLimits::default()
                },
                &mut || Ok(())
            ),
            Err(Error::Capacity { .. })
        ));
    }
    let foreign = Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let field = foreign
        .definition(Kind::Cdc, "ENS", None)
        .ok_or("foreign CDC")?
        .children()
        .next()
        .ok_or("foreign field")?;
    assert!(matches!(
        set.field_type(field, SetLimits::default(), &mut || Ok(())),
        Err(Error::Reference { .. })
    ));
    Ok(())
}

/// Base and leaf originals are retained separately by the same canonical namespace resolver.
fn original(conflict: bool) -> Result<Document, Error> {
    let inherited = if conflict {
        r#"<Literal name="competing" literalVal="1"/>"#
    } else {
        r#"<Literal name="Warning" literalVal="2"/>"#
    };
    let xml = format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Test" version="2007" revision="B"><Copyright><Notice>Synthetic enum</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><Enumerations><Enumeration name="Base" titleID="base"><Literal name="Ok" literalVal="1"/></Enumeration><Enumeration name="State" titleID="state" inheritedFrom="Base">{inherited}</Enumeration></Enumerations></NS>"#
    );
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// Arbitrary local IDs and declared subsets are instantiated by the actual SCL compiler.
fn declaration(
    id: &str,
    values: &str,
) -> Result<ng_proto_iec61850::engineering::Model, Box<dyn StdError>> {
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="enum-source"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="Health" type="Ens"/></LNodeType><DOType id="Ens" cdc="ENS"><DA name="stVal" fc="ST" bType="Enum" type="{id}"/></DOType><EnumType id="{id}">{values}</EnumType></DataTypeTemplates></SCL>"#
    );
    Ok(SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}

#[test]
fn private_ids_full_values_subsets_and_conflicts_keep_distinct_semantics(
) -> Result<(), Box<dyn StdError>> {
    let doc = original(false)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let original = doc
        .definition(Kind::Enumeration, "State", None)
        .ok_or("enum")?;
    for (id, values, expected) in [
        (
            "PrivateHealth",
            r#"<EnumVal ord="1">Ok</EnumVal><EnumVal ord="2">Warning</EnumVal>"#,
            EnumerationRelationship::Equivalent,
        ),
        (
            "SubsetHealth",
            r#"<EnumVal ord="2">Warning</EnumVal>"#,
            EnumerationRelationship::CompatibleSubset,
        ),
        (
            "WrongHealth",
            r#"<EnumVal ord="1">Alarm</EnumVal>"#,
            EnumerationRelationship::Conflict,
        ),
        (
            "ExtraHealth",
            r#"<EnumVal ord="3">Alarm</EnumVal>"#,
            EnumerationRelationship::Conflict,
        ),
    ] {
        let model = declaration(id, values)?;
        let field = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0].children[0];
        let result =
            set.assess_enumeration(original, field, SetLimits::default(), &mut || Ok(()))?;
        assert_eq!(result.local_type_id, id);
        assert_eq!(result.relationship, expected);
        assert!(result.members.iter().all(|member| member
            .originals
            .iter()
            .all(|original| original.kind() == Kind::Literal)));
    }
    Ok(())
}

#[test]
fn competing_inherited_ordinals_never_acquire_leaf_override_authority(
) -> Result<(), Box<dyn StdError>> {
    let doc = original(true)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration("Private", r#"<EnumVal ord="1">competing</EnumVal>"#)?;
    let field = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0].children[0];
    let result = set.assess_enumeration(
        doc.definition(Kind::Enumeration, "State", None)
            .ok_or("enum")?,
        field,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(
        result.relationship,
        EnumerationRelationship::OriginalAmbiguity
    );
    assert_eq!(result.members[0].originals.len(), 2);
    assert_eq!(result.members[0].agreement, None);
    Ok(())
}

#[test]
fn complete_enum_lineage_result_and_last_cancellation_are_bounded() -> Result<(), Box<dyn StdError>>
{
    let doc = original(false)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let model = declaration(
        "Private",
        r#"<EnumVal ord="1">Ok</EnumVal><EnumVal ord="2">Warning</EnumVal>"#,
    )?;
    let field = &model.servers()[0].logical_devices[0].logical_nodes[0].objects[0].children[0];
    let original = doc
        .definition(Kind::Enumeration, "State", None)
        .ok_or("enum")?;
    let mut calls = 0;
    let result = set.assess_enumeration(original, field, SetLimits::default(), &mut || {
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
        SetLimits {
            max_depth: 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.assess_enumeration(original, field, limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut now = 0;
    assert!(matches!(
        set.assess_enumeration(original, field, SetLimits::default(), &mut || {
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
