//! Inherited member evidence keeps exact original owners and never hides competing declarations.

use ng_proto_iec61850::nsd::{
    set::{
        Limits as SetLimits, MappingPrimitive, MemberKey, MemberQuery, MemberResolution,
        NamespaceSet, ServiceBinding,
    },
    Document, Error, Kind, Limits, NamespaceIdentity, Role,
};
use std::{env, error::Error as StdError, fs, path::PathBuf};

/// Each fixture is an actual parsed immutable original with explicit B6 coordinates.
fn parse(id: &str, dependency: &str, body: &str) -> Result<Document, Error> {
    let xml = format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="{id}" version="2007" revision="B" release="6"><Copyright><Notice>Synthetic inherited source</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright>{dependency}{body}</NS>"#
    );
    Document::parse(
        xml.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// Query coordinates borrow the admitted component instead of constructing detached owners.
fn identity(doc: &Document) -> Result<&NamespaceIdentity, Box<dyn StdError>> {
    Ok(&doc
        .identity()
        .component()
        .ok_or("missing component")?
        .namespace)
}

const BASE: &str = r#"<BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/></PresenceConditions><Enumerations><Enumeration name="State" titleID="StateTitle"><Literal name="" literalVal="0"/><Literal name="µ" literalVal="-6"/></Enumeration></Enumerations><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC></CDCs><LNClasses><AbstractLNClass name="Core"><DataObject name="Health" type="SPS"/></AbstractLNClass><AbstractLNClass name="Empty" base="Core"/><LNClass name="GGIO" base="Empty"><DataObject name="Local" type="SPS" presCond="O"/></LNClass></LNClasses>"#;

/// Concrete imported extension, empty abstract base and original member order retain provenance.
#[test]
fn ln_and_enum_lineages_retain_exact_members_and_declaring_components(
) -> Result<(), Box<dyn StdError>> {
    let docs = [
        parse("Base", "", BASE)?,
        parse(
            "Model",
            r#"<DependsOn id="Base" version="2007" revision="B"/>"#,
            r#"<Enumerations><Enumeration name="Derived" titleID="DerivedTitle" inheritedFrom="State"><Literal name="new" literalVal="2"/></Enumeration></Enumerations><LNClasses><LNClass name="GGIO" isExtension="true"><DataObject name="Added" type="SPS" presCond="O"/></LNClass></LNClasses>"#,
        )?,
    ];
    let set = NamespaceSet::resolve(&docs, [], SetLimits::default(), &mut || Ok(()))?;
    let classes = set
        .lineage(identity(&docs[1])?, Kind::LnClass, "GGIO")?
        .ok_or("missing lineage")?
        .map(|class| {
            (
                class.attribute("name"),
                class.component().map(|v| v.namespace.id.as_ref()),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        classes,
        [
            (Some("GGIO"), Some("Model")),
            (Some("GGIO"), Some("Base")),
            (Some("Empty"), Some("Base")),
            (Some("Core"), Some("Base"))
        ]
    );
    let members = set
        .lineage(identity(&docs[1])?, Kind::LnClass, "GGIO")?
        .ok_or("missing lineage")?
        .members()
        .map(|member| {
            (
                member.declaration.attribute("name"),
                member.declaring_class.attribute("name"),
                member.depth,
                member
                    .declaration
                    .component()
                    .map(|v| v.namespace.id.as_ref()),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        members,
        [
            (Some("Added"), Some("GGIO"), 0, Some("Model")),
            (Some("Local"), Some("GGIO"), 1, Some("Base")),
            (Some("Health"), Some("Core"), 3, Some("Base"))
        ]
    );
    let health = set.member(
        MemberQuery {
            namespace: identity(&docs[1])?,
            kind: Kind::LnClass,
            definition: "GGIO",
            member: MemberKey::DataObject("Health"),
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let MemberResolution::Unique(health) = health.resolution() else {
        return Err("expected unique Health".into());
    };
    assert_eq!(health.depth, 3);
    assert_eq!(health.declaration.attribute("type"), Some("SPS"));
    let literal = set.member(
        MemberQuery {
            namespace: identity(&docs[1])?,
            kind: Kind::Enumeration,
            definition: "Derived",
            member: MemberKey::Literal(-6),
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let MemberResolution::Unique(literal) = literal.resolution() else {
        return Err("expected inherited ordinal".into());
    };
    assert_eq!(literal.declaration.attribute("name"), Some("µ"));
    assert_eq!(literal.declaring_class.attribute("name"), Some("State"));
    assert_eq!(literal.depth, 1);
    assert!(set
        .member(
            MemberQuery {
                namespace: identity(&docs[1])?,
                kind: Kind::Enumeration,
                definition: "Derived",
                member: MemberKey::Literal(99)
            },
            SetLimits::default(),
            &mut || Ok(())
        )?
        .candidates()
        .is_empty());
    Ok(())
}

/// A name or ordinal collision stays ambiguous even if traversal encounters a local candidate first.
#[test]
fn inherited_conflicts_never_receive_implicit_override_authority() -> Result<(), Box<dyn StdError>>
{
    let doc=parse("Conflict","",&BASE.replace("</Enumerations>",r#"<Enumeration name="Derived" titleID="DerivedTitle" inheritedFrom="State"><Literal name="different" literalVal="0"/></Enumeration></Enumerations>"#).replace("name=\"Local\"","name=\"Health\""))?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    for (kind, definition, member) in [
        (Kind::LnClass, "GGIO", MemberKey::DataObject("Health")),
        (Kind::Enumeration, "Derived", MemberKey::Literal(0)),
    ] {
        let evidence = set.member(
            MemberQuery {
                namespace: identity(&doc)?,
                kind,
                definition,
                member,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(evidence.candidates().len(), 2);
        assert!(
            matches!(evidence.resolution(),MemberResolution::Conflict(candidates) if candidates.len()==2)
        );
        assert_ne!(
            evidence.candidates()[0].declaration.offset(),
            evidence.candidates()[1].declaration.offset()
        );
    }
    assert!(matches!(
        set.member(
            MemberQuery {
                namespace: identity(&doc)?,
                kind: Kind::LnClass,
                definition: "GGIO",
                member: MemberKey::Literal(0)
            },
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    assert!(matches!(
        set.lineage(identity(&doc)?, Kind::Cdc, "SPS"),
        Err(Error::Unsupported { .. })
    ));
    Ok(())
}

/// Empty classes still consume depth/work; result storage and final authority cover all candidates.
#[test]
fn lineage_and_member_queries_bound_empty_bases_storage_work_and_final_cancellation(
) -> Result<(), Box<dyn StdError>> {
    let doc = parse("Budget", "", BASE)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let query = || -> Result<MemberQuery<'_>, Box<dyn StdError>> {
        Ok(MemberQuery {
            namespace: identity(&doc)?,
            kind: Kind::LnClass,
            definition: "GGIO",
            member: MemberKey::DataObject("Health"),
        })
    };
    let mut calls = 0;
    let evidence = set.member(query()?, SetLimits::default(), &mut || {
        calls += 1;
        Ok(())
    })?;
    assert!(evidence.reserved_bytes() > set.reserved_bytes());
    for limits in [
        SetLimits {
            max_depth: 2,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: evidence.reserved_bytes() - 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_work: 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.member(query()?, limits, &mut || Ok(())),
            Err(Error::Capacity { .. })
        ));
    }
    let mut now = 0;
    assert!(matches!(
        set.member(query()?, SetLimits::default(), &mut || {
            now += 1;
            if now == calls {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    assert!(set
        .lineage(identity(&doc)?, Kind::LnClass, "Absent")?
        .is_none());
    Ok(())
}

/// Actual B6 classes inherit real CommonLN members while service qualification remains explicit.
#[test]
#[ignore = "requires independently downloaded unmodified IEC data/service originals"]
fn official_b6_ln_members_are_resolved_from_their_original_declaring_class(
) -> Result<(), Box<dyn StdError>> {
    let root = PathBuf::from(env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    let mut docs = Vec::new();
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B6.Light/IEC_61850-{part}_2007B6.nsd"
        )))?;
        docs.push(Document::parse(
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
    let set = NamespaceSet::resolve(
        &docs,
        [ServiceBinding {
            service: &service,
            applicability: &app,
            data: docs[1]
                .identity()
                .component()
                .ok_or("missing data component")?,
            primitives: &[MappingPrimitive::Octet6, MappingPrimitive::Octet16],
        }],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let evidence = set.member(
        MemberQuery {
            namespace: identity(&docs[2])?,
            kind: Kind::LnClass,
            definition: "GGIO",
            member: MemberKey::DataObject("Beh"),
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let MemberResolution::Unique(member) = evidence.resolution() else {
        return Err("expected actual inherited Beh".into());
    };
    assert!(member.depth > 0);
    assert_eq!(member.declaration.attribute("type"), Some("ENS"));
    assert_eq!(member.declaring_class.kind(), Kind::AbstractLnClass);
    assert_eq!(
        member.declaration.component(),
        docs[2].identity().component()
    );
    Ok(())
}
