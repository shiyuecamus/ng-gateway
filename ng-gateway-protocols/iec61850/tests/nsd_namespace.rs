//! Namespace names bind exact pinned originals without inventing revisions or component releases.

use ng_proto_iec61850::nsd::{
    namespace::{Binding, Name},
    set::{Limits as SetLimits, NamespaceSet},
    Document, Error, Limits, Role,
};
use ng_proto_iec61850::{
    engineering::{
        namespace::{Limits as DeclarationLimits, Selection},
        PathComponent,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::error::Error as StdError;

/// Minimal schema-shaped originals keep namespace purpose and component release explicit.
fn document(id: &str, purpose: &str, release: u8) -> Result<Document, Error> {
    let xml = format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="{id}" version="2007" revision="B" release="{release}" namespaceType="{purpose}"><Copyright><Notice>Synthetic namespace binding</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright></NS>"#
    );
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

#[test]
fn namespace_name_keeps_exact_identifier_publication_and_missing_revision(
) -> Result<(), Box<dyn StdError>> {
    let name = Name::try_from("IEC 61850-7-4:2007B")?;
    assert_eq!(name.id, "IEC 61850-7-4");
    assert_eq!(name.year, 2007);
    assert_eq!(name.revision, Some('B'));
    assert!(!name.transitional);
    let name = Name::try_from("Vendor:Domain:2003")?;
    assert_eq!(name.id, "Vendor:Domain");
    assert_eq!(name.revision, None);
    assert!(Name::try_from("(Tr) IEC 61850-90-4:2011A")?.transitional);
    for value in [
        "",
        "Core",
        ":2007B",
        " Core:2007B",
        "Core :2007B",
        "Core:2007b",
        "Core:2007B6",
        "Core:+2007B",
        "Core:2007B ",
        "Core:\u{a0}2007B",
    ] {
        assert!(Name::try_from(value).is_err(), "{value}");
    }
    Ok(())
}

#[test]
fn exact_binding_uses_pinned_release_and_never_selects_a_revision_default(
) -> Result<(), Box<dyn StdError>> {
    let original = document("IEC 61850-7-4", "domain", 6)?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let Binding::Matched(component) = set.bind_namespace_name(
        Name::try_from("IEC 61850-7-4:2007B")?,
        SetLimits::default(),
        &mut || Ok(()),
    )?
    else {
        return Err("missing exact pin".into());
    };
    assert!(std::ptr::eq(
        component,
        original.identity().component().ok_or("component")?
    ));
    assert_eq!(component.release, 6);
    for value in [
        "IEC61850-7-4:2007B",
        "IEC 61850-7-4:2007A",
        "IEC 61850-7-4:2020B",
    ] {
        assert!(matches!(
            set.bind_namespace_name(Name::try_from(value)?, SetLimits::default(), &mut || Ok(()))?,
            Binding::Missing
        ));
    }
    assert!(matches!(
        set.bind_namespace_name(
            Name::try_from("IEC 61850-7-4:2007")?,
            SetLimits::default(),
            &mut || Ok(())
        )?,
        Binding::UnspecifiedRevision
    ));
    Ok(())
}

#[test]
fn transitional_marker_requires_the_actual_original_purpose() -> Result<(), Box<dyn StdError>> {
    for (purpose, valid) in [("transitional", true), ("private", false)] {
        let original = document("Test", purpose, 3)?;
        let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
        let result = set.bind_namespace_name(
            Name::try_from("(Tr) Test:2007B")?,
            SetLimits::default(),
            &mut || Ok(()),
        );
        match result {
            Ok(Binding::Matched(_)) => assert!(valid),
            Err(Error::NamespacePurpose { .. }) => assert!(!valid),
            _ => return Err("unexpected purpose binding".into()),
        }
        if valid {
            assert!(matches!(
                set.bind_namespace_name(
                    Name::try_from("Test:2007B")?,
                    SetLimits::default(),
                    &mut || Ok(())
                ),
                Err(Error::NamespacePurpose { .. })
            ));
        }
    }
    Ok(())
}

#[test]
fn binding_retains_complete_limits_and_final_cancellation() -> Result<(), Box<dyn StdError>> {
    let originals = [document("A", "basic", 1)?, document("B", "private", 6)?];
    let set = NamespaceSet::resolve(&originals, [], SetLimits::default(), &mut || Ok(()))?;
    let name = Name::try_from("A:2007B")?;
    for limits in [
        SetLimits {
            max_namespaces: 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_work: 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: set.reserved_bytes(),
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.bind_namespace_name(name, limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut calls = 0;
    set.bind_namespace_name(name, SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    let mut now = 0;
    assert!(matches!(
        set.bind_namespace_name(name, SetLimits::default(), &mut || {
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

/// Real SCL and NSD compilers supply all originals used by the joint declaration binding.
#[test]
fn inherited_declaration_namespaces_keep_actual_cdc_definition_owner(
) -> Result<(), Box<dyn StdError>> {
    let copyright = r#"<Copyright><Notice>Synthetic joint source</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright>"#;
    let root = |id: &str, body: &str| {
        format!(
            r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="{id}" version="2007" revision="B" release="6">{copyright}{body}</NS>"#
        )
    };
    let base = Document::parse(root("Base", r#"<BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC></CDCs>"#).as_bytes(), Role::Data, Limits::default(), &mut || Ok(()))?;
    let domain = Document::parse(root("Domain", r#"<DependsOn id="Base" version="2007" revision="B"/><LNClasses><LNClass name="GGIO"><DataObject name="Ind" type="SPS"/></LNClass></LNClasses>"#).as_bytes(), Role::Data, Limits::default(), &mut || Ok(()))?;
    let set = NamespaceSet::resolve([&base, &domain], [], SetLimits::default(), &mut || Ok(()))?;
    for (ln_field, data_field, missing) in [
        ("", "", false),
        (
            r#"<DA name="lnNs" fc="EX" bType="VisString255"/>"#,
            "",
            true,
        ),
        (
            "",
            r#"<DA name="dataNs" fc="EX" bType="VisString255"/>"#,
            true,
        ),
    ] {
        let xml = format!(
            r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="namespace-joint"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>Domain:2007B</Val></DA>{ln_field}</DOType><DOType id="Sps" cdc="SPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/>{data_field}</DOType></DataTypeTemplates></SCL>"#
        );
        let model = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
        let path = [PathComponent {
            name: "Ind".into(),
            indices: Vec::new(),
        }];
        let declaration = model.servers()[0].namespace_declarations(
            Selection {
                domain: "IEDLD",
                logical_node: "GGIO1",
                object: &path,
            },
            DeclarationLimits::default(),
            &mut || Ok(()),
        )?;
        let mut calls = 0;
        let bound = set.bind_declaration_namespaces(
            &declaration,
            ng_proto_iec61850::nsd::namespace::Rules::Iec71Edition2,
            SetLimits::default(),
            &mut || {
                calls += 1;
                Ok(())
            },
        )?;
        if missing {
            assert!(matches!(
                bound.data,
                ng_proto_iec61850::nsd::namespace::State::Unknown {
                    reason: ng_proto_iec61850::nsd::namespace::Unknown::UnspecifiedValue,
                    ..
                }
            ));
            assert!(bound.cdc_definition.is_none());
        } else {
            assert_eq!(
                bound
                    .logical_node_definition
                    .ok_or("LN definition")?
                    .component(),
                domain.identity().component()
            );
            assert_eq!(
                bound.cdc_definition.ok_or("CDC definition")?.component(),
                base.identity().component()
            );
            assert!(matches!(
                bound.cdc,
                ng_proto_iec61850::nsd::namespace::State::Definition(_)
            ));
            let ng_proto_iec61850::nsd::namespace::State::Matched { component, value } = bound.data
            else {
                return Err("inherited data namespace missing".into());
            };
            assert_eq!(
                component,
                domain.identity().component().ok_or("domain component")?
            );
            assert!(matches!(
                value.level,
                ng_proto_iec61850::nsd::namespace::Level::LogicalDevice
            ));
        }
        for limits in [
            SetLimits {
                max_work: 1,
                ..SetLimits::default()
            },
            SetLimits {
                max_bytes: set.reserved_bytes(),
                ..SetLimits::default()
            },
        ] {
            assert!(matches!(
                set.bind_declaration_namespaces(
                    &declaration,
                    ng_proto_iec61850::nsd::namespace::Rules::Iec71Edition2,
                    limits,
                    &mut || Ok(())
                ),
                Err(Error::Capacity { .. })
            ));
        }
        let mut now = 0;
        assert!(matches!(
            set.bind_declaration_namespaces(
                &declaration,
                ng_proto_iec61850::nsd::namespace::Rules::Iec71Edition2,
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
    }
    Ok(())
}
