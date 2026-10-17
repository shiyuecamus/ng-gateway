//! Independent XSD whitespace and literal identity facts must match bounded kernel semantics.

use ng_proto_iec61850::nsd::{schema::Format, Document, Error, Identity, Kind, Limits, Role};
use std::{error::Error as StdError, fs, process::Command};

/// Each original supplies its own grammar tuple; no root component chooses a schema.
fn source(format: Format, role: Role, attributes: &str, body: &str) -> String {
    let root = match role {
        Role::Data => "NS",
        Role::Service => "ServiceNS",
        Role::Applicability => "ApplicableServiceNS",
    };
    let tuple = match format {
        Format::V2016 => "",
        Format::V2017B5 => r#"nsdVersion=" 2017 " nsdRevision=" B " nsdRelease=" 5 ""#,
        Format::V2017B6 => r#"nsdVersion=" 2017 " nsdRevision=" B " nsdRelease=" 6 ""#,
    };
    format!(
        r#"<{root} xmlns="http://www.iec.ch/61850/2016/NSD" {tuple} {attributes}><Copyright><Notice> A&#x9;B </Notice><License uri="  https://example.invalid/&#x9;license  " kind=" Private "> Original&#x9;text </License></Copyright>{body}</{root}>"#
    )
}

/// Attribute categories derive from their schema, while documentary element text stays intact.
#[test]
fn all_grammars_apply_replace_and_collapse_without_unicode_trimming(
) -> Result<(), Box<dyn StdError>> {
    for format in Format::ALL {
        let xml = source(
            format,
            Role::Data,
            r#"id="  Facet&#x9;NS  " version=" 02007 " revision=" B " release=" 003 " publicationStage=" IS ""#,
            r#"<BasicTypes><BasicType name="  BOOLEAN  "/></BasicTypes><PresenceConditions><PresenceCondition name=" M&#x9;O "/></PresenceConditions>
<Enumerations><Enumeration name=" State " titleID=" State&#x9;Title "><Literal name="  on&#x9;&#xA;&#xD;off  " literalVal=" +001 " informative=" true " deprecated=" false "/></Enumeration></Enumerations>"#,
        );
        let doc = Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(doc.format(), format);
        let component = doc.identity().component().ok_or("missing component")?;
        assert_eq!(component.namespace.id.as_ref(), "  Facet NS  ");
        assert_eq!(
            (
                component.namespace.version,
                component.namespace.revision,
                component.release
            ),
            (2007, 'B', 3)
        );
        assert!(doc.definition(Kind::BasicType, "BOOLEAN", None).is_some());
        assert!(doc
            .definition(Kind::PresenceCondition, " M O ", None)
            .is_some());
        let state = doc
            .definition(Kind::Enumeration, "State", None)
            .ok_or("missing canonical enum")?;
        assert_eq!(state.attribute("titleID"), Some(" State Title "));
        let literal = state.children().next().ok_or("missing literal")?;
        assert_eq!(literal.attribute("name"), Some("  on   off  "));
        assert_eq!(literal.attribute("literalVal"), Some("+001"));
        assert_eq!(literal.attribute("informative"), Some("true"));
        let copyright = doc
            .root()
            .children()
            .find(|child| child.kind() == Kind::Copyright)
            .ok_or("missing copyright")?;
        let notice = copyright
            .children()
            .find(|child| child.kind() == Kind::Notice)
            .ok_or("missing notice")?;
        assert_eq!(notice.text(), " A\tB ");
        let license = copyright
            .children()
            .find(|child| child.kind() == Kind::License)
            .ok_or("missing license")?;
        assert_eq!(
            license.attribute("uri"),
            Some("  https://example.invalid/ license  ")
        );
        assert_eq!(license.attribute("kind"), Some("Private"));
        assert_eq!(license.text(), " Original\ttext ");
        for original in [" 02007 ", " 003 "] {
            let signed = xml.replace(original, &format!(" +{} ", original.trim_matches(' ')));
            assert!(matches!(
                Document::parse(
                    signed.as_bytes(),
                    Role::Data,
                    Limits::default(),
                    &mut || Ok(())
                ),
                Err(Error::Invalid {
                    reason: "NSD unsigned integer lexical value",
                    ..
                })
            ));
        }
        for (attribute, value) in [
            ("literalVal", "&#xA0;1&#xA0;"),
            ("informative", "&#xA0;true&#xA0;"),
        ] {
            let broken = xml.replace(
                if attribute == "literalVal" {
                    " +001 "
                } else {
                    " true "
                },
                value,
            );
            assert!(matches!(
                Document::parse(
                    broken.as_bytes(),
                    Role::Data,
                    Limits::default(),
                    &mut || Ok(())
                ),
                Err(Error::Invalid { .. })
            ));
        }
    }
    Ok(())
}

/// Service and applicability coordinates use their own schema facets and role identity owners.
#[test]
fn service_and_applicability_facets_keep_independent_original_identities(
) -> Result<(), Box<dyn StdError>> {
    for format in Format::ALL {
        let service = source(
            format,
            Role::Service,
            r#"id="Mapping" version=" 02003 " revision=" A " release=" 004 ""#,
            r#"<ServiceConstructedAttributes><ServiceConstructedAttribute titleID="OperateTitle" name=" Oper " typeKindParameterized=" true "><SubDataAttribute name=" ctlVal " typeKind=" undefined " presCond=" M&#x9;O "/></ServiceConstructedAttribute></ServiceConstructedAttributes>"#,
        );
        let service = Document::parse(
            service.as_bytes(),
            Role::Service,
            Limits::default(),
            &mut || Ok(()),
        )?;
        let oper = service
            .definition(Kind::ServiceConstructedAttribute, "Oper", None)
            .ok_or("missing Oper")?;
        let field = oper.children().next().ok_or("missing open ctlVal")?;
        assert_eq!(field.attribute("name"), Some("ctlVal"));
        assert_eq!(field.attribute("typeKind"), Some("undefined"));
        assert_eq!(field.attribute("presCond"), Some(" M O "));
        let app = source(
            format,
            Role::Applicability,
            r#"version=" 0002 " date=" 2025-04-28T12:00:00Z ""#,
            r#"<ServiceNsUsage id="Mapping" version=" 02003 " revision=" A "><AppliesTo id="Core" version=" 02007 " revision=" B " release=" 006 "/></ServiceNsUsage>"#,
        );
        let app = Document::parse(
            app.as_bytes(),
            Role::Applicability,
            Limits::default(),
            &mut || Ok(()),
        )?;
        let Identity::Applicability(identity) = app.identity() else {
            return Err("wrong application role".into());
        };
        assert_eq!(identity.version, 2);
        assert_eq!(identity.date.as_ref(), "2025-04-28T12:00:00Z");
        assert!(app.identity().component().is_none());
        let usage = app
            .root()
            .children()
            .find(|child| child.kind() == Kind::ServiceUsage)
            .ok_or("missing service usage")?;
        let applies = usage.children().next().ok_or("missing AppliesTo")?;
        let reference = applies.reference().ok_or("missing typed reference")?;
        assert_eq!(reference.release, Some(6));
        assert_eq!(
            (reference.namespace.version, reference.namespace.revision),
            (2007, 'B')
        );
    }
    Ok(())
}

/// Original enum identity permits deprecation label reuse but never an ordinal or status collision.
#[test]
fn unicode_literal_lengths_and_deprecation_status_preserve_exact_schema_identity(
) -> Result<(), Box<dyn StdError>> {
    for format in Format::ALL {
        let body = r#"<Enumerations><Enumeration name="State" titleID="StateTitle"><Literal name="same" literalVal="-1" deprecated=" true "/><Literal name="same" literalVal="2" deprecated=" false "/></Enumeration></Enumerations>"#;
        let xml = source(format, Role::Data, r#"id="Enum" version="2007""#, body);
        let result = Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        );
        if format == Format::V2016 {
            assert!(matches!(result, Err(Error::Duplicate { .. })));
        } else {
            let doc = result?;
            assert_eq!(
                doc.definition(Kind::Enumeration, "State", None)
                    .ok_or("missing State")?
                    .children()
                    .count(),
                2
            );
        }
        for broken in [
            xml.replace("deprecated=\" true \"", "deprecated=\"0\""),
            xml.replace("literalVal=\"2\"", "literalVal=\"-1\""),
        ] {
            assert!(matches!(
                Document::parse(
                    broken.as_bytes(),
                    Role::Data,
                    Limits::default(),
                    &mut || Ok(())
                ),
                Err(Error::Duplicate { .. })
            ));
        }
        for count in [127, 128] {
            let label = "🧪".repeat(count);
            let xml = source(
                format,
                Role::Data,
                r#"id="Enum" version="2007""#,
                &format!(
                    r#"<Enumerations><Enumeration name="State" titleID="StateTitle"><Literal name="{label}" literalVal="1"/></Enumeration></Enumerations>"#
                ),
            );
            let result = Document::parse(
                xml.as_bytes(),
                Role::Data,
                Limits::default(),
                &mut || Ok(()),
            );
            if count == 127 {
                result?;
            } else {
                assert!(matches!(result, Err(Error::Invalid { .. })));
            }
        }
    }
    Ok(())
}

/// Facet scans/new allocations and final acceptance share the original caller authority.
#[test]
fn facet_allocations_work_and_final_cancellation_are_bounded() -> Result<(), Box<dyn StdError>> {
    let xml = source(
        Format::V2017B6,
        Role::Data,
        r#"id="Limits" version="2007""#,
        r#"<Enumerations><Enumeration name=" State " titleID=" State&#x9;Title "><Literal name=" on&#x9;off " literalVal=" 1 "/></Enumeration></Enumerations>"#,
    );
    let mut calls = 0;
    let doc = Document::parse(xml.as_bytes(), Role::Data, Limits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    assert!(matches!(
        Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits {
                max_bytes: doc.retained_bytes() - 1,
                ..Limits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    assert!(matches!(
        Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits {
                max_work: 10,
                ..Limits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    let mut now = 0;
    assert!(matches!(
        Document::parse(xml.as_bytes(), Role::Data, Limits::default(), &mut || {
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

/// Original embedded schema independently accepts/rejects the exact tested source bytes.
#[test]
#[ignore = "requires independent xmllint; semantic assertions also run without external tools"]
fn original_xsd_and_kernel_agree_on_whitespace_and_deprecation_vectors(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let validator = std::env::var_os("NG__GENERAL__ENGINEERING__VALIDATOR_PATH")
        .unwrap_or_else(|| "xmllint".into());
    for format in Format::ALL {
        let schemas = directory.path().join(format.identifier());
        fs::create_dir(&schemas)?;
        for (name, bytes) in format.files() {
            fs::write(schemas.join(name), bytes)?;
        }
        for (role, attributes, body) in [
            (
                Role::Service,
                r#"id="Mapping" version=" 02003 " revision=" A " release=" 004 ""#,
                r#"<ServiceConstructedAttributes><ServiceConstructedAttribute titleID="OperateTitle" name=" Oper " typeKindParameterized=" true "><SubDataAttribute name=" ctlVal " typeKind=" undefined " presCond=" M&#x9;O "/></ServiceConstructedAttribute></ServiceConstructedAttributes>"#,
            ),
            (
                Role::Applicability,
                r#"version=" 0002 " date=" 2025-04-28T12:00:00Z ""#,
                r#"<ServiceNsUsage id="Mapping" version=" 02003 " revision=" A "><AppliesTo id="Core" version=" 02007 " revision=" B " release=" 006 "/></ServiceNsUsage>"#,
            ),
        ] {
            let xml = source(format, role, attributes, body);
            let file = schemas.join(format!("{role:?}.xml"));
            fs::write(&file, &xml)?;
            let output = Command::new(&validator)
                .args(["--nonet", "--noout", "--schema"])
                .arg(schemas.join("NSD.xsd"))
                .arg(&file)
                .output()?;
            assert!(
                output.status.success(),
                "{} {role:?}: {}",
                format.identifier(),
                String::from_utf8_lossy(&output.stderr)
            );
            Document::parse(xml.as_bytes(), role, Limits::default(), &mut || Ok(()))?;
        }
        for (name, body, accepted) in [
            (
                "tab",
                r#"<Literal name="  on&#x9;off  " literalVal=" 1 "/>"#,
                true,
            ),
            (
                "nbsp",
                r#"<Literal name="on" literalVal="&#xA0;1&#xA0;"/>"#,
                false,
            ),
            (
                "deprecation",
                r#"<Literal name="same" literalVal="1" deprecated="true"/><Literal name="same" literalVal="2" deprecated="false"/>"#,
                format != Format::V2016,
            ),
        ] {
            let xml = source(
                format,
                Role::Data,
                r#"id="CrossCheck" version="2007" revision=" B ""#,
                &format!(
                    r#"<Enumerations><Enumeration name="State" titleID="StateTitle">{body}</Enumeration></Enumerations>"#
                ),
            );
            let file = schemas.join(format!("{name}.nsd"));
            fs::write(&file, &xml)?;
            let schema = schemas.join("NSD.xsd");
            let output = Command::new(&validator)
                .args(["--nonet", "--noout", "--schema"])
                .arg(&schema)
                .arg(&file)
                .output()?;
            assert_eq!(
                output.status.success(),
                accepted,
                "{} {name}: {}",
                format.identifier(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                Document::parse(
                    xml.as_bytes(),
                    Role::Data,
                    Limits::default(),
                    &mut || Ok(())
                )
                .is_ok(),
                accepted
            );
        }
    }
    Ok(())
}
