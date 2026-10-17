//! Independent NSD evidence and dialect/resource rejection; no runtime grants are asserted.

use ng_proto_iec61850::nsd::{Document, Error, Kind, Limits, Role};
use std::{env, error::Error as StdError, fs, path::PathBuf};

const DOCUMENT: &[u8] = br#"<n:NS xmlns:n="http://www.iec.ch/61850/2016/NSD" id="Example" version="2007" revision="B" release="3">
 <n:Copyright><n:Notice>Original notice</n:Notice><n:License uri="https://example.invalid/license" kind="Standard"/></n:Copyright>
 <n:DependsOn id="Base" version="2007" revision="B"/>
 <n:CDCs><n:CDC name="SPS"><n:DataAttribute name="stVal" fc="ST" type="BOOLEAN" presCond="M" dchg="true"/>
 <n:DataAttribute name="q" fc="ST" type="Quality" presCond="M" qchg="true"/>
 <n:DataAttribute name="t" fc="ST" type="Timestamp" presCond="M"/>
 <n:DataAttribute name="dataNs" fc="EX" type="VisString255" presCond="MOdataNs"/></n:CDC></n:CDCs>
 <n:Enumerations><n:Enumeration name="State"><n:Literal name="negative" literalVal="-1"/></n:Enumeration></n:Enumerations>
</n:NS>"#;

/// Original conditions, service/type/FC facts and enum ordinals remain source-owned.
#[test]
fn nsd_preserves_namespace_release_complete_fields_and_unevaluated_presence(
) -> Result<(), Box<dyn StdError>> {
    let ns = Document::parse(DOCUMENT, Role::Data, Limits::default(), &mut || Ok(()))?;
    assert_eq!(
        ns.identity()
            .component()
            .ok_or("missing component identity")?
            .namespace
            .id
            .as_ref(),
        "Example"
    );
    assert_eq!(
        ns.identity()
            .component()
            .ok_or("missing component identity")?
            .namespace
            .version,
        2007
    );
    assert_eq!(
        ns.identity()
            .component()
            .ok_or("missing component identity")?
            .namespace
            .revision,
        'B'
    );
    assert_eq!(
        ns.identity()
            .component()
            .ok_or("missing component identity")?
            .release,
        3
    );
    let cdc = ns.definition(Kind::Cdc, "SPS", None).ok_or("missing CDC")?;
    assert_eq!(cdc.children().count(), 4);
    let data_ns = cdc
        .children()
        .find(|field| field.attribute("name") == Some("dataNs"))
        .ok_or("missing namespace condition")?;
    assert_eq!(data_ns.attribute("presCond"), Some("MOdataNs"));
    assert_eq!(data_ns.attribute("fc"), Some("EX"));
    assert_eq!(
        ns.identity()
            .data()
            .ok_or("missing data namespace")?
            .dependencies[0]
            .namespace
            .id
            .as_ref(),
        "Base"
    );
    let enumeration = ns
        .definition(Kind::Enumeration, "State", None)
        .ok_or("missing enum")?;
    assert_eq!(
        enumeration
            .children()
            .next()
            .ok_or("missing ordinal")?
            .attribute("literalVal"),
        Some("-1")
    );
    Ok(())
}

/// Wrong dialect, explicit bad coordinates, duplicate positions and metadata conflicts deny.
#[test]
fn nsd_rejects_dialect_scope_corruption_and_coordinate_fallback() -> Result<(), Box<dyn StdError>> {
    let original = std::str::from_utf8(DOCUMENT)?;
    for changed in [
        original.replace(
            "http://www.iec.ch/61850/2016/NSD",
            "http://www.iec.ch/61850/2003/SCL",
        ),
        original.replace("revision=\"B\"", "revision=\"\""),
        original.replace("release=\"3\"", "release=\"0\""),
        original.replace("dchg=\"true\"", "dchg=\"yes\""),
        original.replace("</n:CDCs>", "<n:CDC name=\"SPS\"/></n:CDCs>"),
        original.replace("<n:Enumerations>", "<n:Unknown/><n:Enumerations>"),
        original.replace(
            "<n:DependsOn",
            "<n:Changes version=\"\" revision=\"\"/><n:DependsOn",
        ),
    ] {
        assert!(Document::parse(
            changed.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(())
        )
        .is_err());
    }
    Ok(())
}

/// Complete compact storage/work is admitted; cancellation cannot return a partial namespace.
#[test]
fn nsd_limits_and_caller_cancellation_cover_complete_definition_work() {
    for limits in [
        Limits {
            max_bytes: 1,
            ..Limits::default()
        },
        Limits {
            max_work: 1,
            ..Limits::default()
        },
        Limits {
            max_nodes: 1,
            ..Limits::default()
        },
    ] {
        assert!(Document::parse(DOCUMENT, Role::Data, limits, &mut || Ok(())).is_err());
    }
    let mut remaining = 3;
    let result = Document::parse(DOCUMENT, Role::Data, Limits::default(), &mut || {
        remaining -= 1;
        if remaining == 0 {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    });
    assert!(matches!(result, Err(Error::Cancelled)));
}

/// Schema coordinates cannot be guessed from a component release or namespace purpose.
#[test]
fn nsd_b5_preserves_independent_schema_purpose_and_dependency_facts(
) -> Result<(), Box<dyn StdError>> {
    let source = std::str::from_utf8(DOCUMENT)?;
    let b5 = source.replace(
        "id=\"Example\"",
        "nsdVersion=\"2017\" nsdRevision=\"B\" nsdRelease=\"5\" id=\"Example\"",
    );
    let parsed = Document::parse(b5.as_bytes(), Role::Data, Limits::default(), &mut || Ok(()))?;
    assert_eq!(
        parsed.format(),
        ng_proto_iec61850::nsd::schema::Format::V2017B5
    );
    assert_eq!(
        parsed
            .identity()
            .component()
            .ok_or("missing component identity")?
            .release,
        3
    );
    assert_eq!(
        parsed
            .identity()
            .data()
            .ok_or("missing data namespace")?
            .purpose,
        Some(ng_proto_iec61850::nsd::NamespaceType::Basic)
    );
    let old = Document::parse(DOCUMENT, Role::Data, Limits::default(), &mut || Ok(()))?;
    assert_eq!(
        old.identity()
            .data()
            .ok_or("missing data namespace")?
            .purpose,
        None
    );
    for (purpose, relationship, expected_purpose, expected_relationship) in [
        (
            "domain",
            "includes",
            ng_proto_iec61850::nsd::NamespaceType::Domain,
            ng_proto_iec61850::nsd::DependencyType::Includes,
        ),
        (
            "private",
            "extends",
            ng_proto_iec61850::nsd::NamespaceType::Private,
            ng_proto_iec61850::nsd::DependencyType::Extends,
        ),
    ] {
        let changed = b5
            .replace(
                "id=\"Example\"",
                &format!("namespaceType=\"{purpose}\" id=\"Example\""),
            )
            .replace(
                "<n:DependsOn",
                &format!("<n:DependsOn dependencyType=\"{relationship}\""),
            );
        let parsed = Document::parse(
            changed.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(
            parsed
                .identity()
                .data()
                .ok_or("missing data namespace")?
                .purpose,
            Some(expected_purpose)
        );
        assert_eq!(
            parsed
                .identity()
                .data()
                .ok_or("missing data namespace")?
                .dependencies[0]
                .kind,
            expected_relationship
        );
        assert_eq!(
            parsed
                .identity()
                .data()
                .ok_or("missing data namespace")?
                .dependencies[0]
                .namespace
                .id
                .as_ref(),
            "Base"
        );
    }
    for changed in [
        source.replace("id=\"Example\"", "namespaceType=\"basic\" id=\"Example\""),
        b5.replace("nsdRevision=\"B\" ", ""),
        b5.replace("nsdRelease=\"5\"", "nsdRelease=\"7\""),
        b5.replace("id=\"Example\"", "namespaceType=\"unknown\" id=\"Example\""),
        b5.replace("<n:DependsOn", "<n:DependsOn dependencyType=\"unknown\""),
    ] {
        assert!(Document::parse(
            changed.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(())
        )
        .is_err());
    }
    Ok(())
}

/// SCSM is a distinct B5 fact; a data namespace alone cannot realize that service type.
#[test]
fn nsd_b5_service_type_facts_never_acquire_a_concrete_data_type_grant(
) -> Result<(), Box<dyn StdError>> {
    let old = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" id="ServiceDependent" version="2007" revision="B">
    <BasicTypes><BasicType name="Address"/></BasicTypes>
    <FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints>
    <PresenceConditions><PresenceCondition name="M"/></PresenceConditions>
    <CDCs><CDC name="Tracked"><DataAttribute name="address" fc="ST" typeKind="SCSM" type="Address"/></CDC></CDCs></NS>"#;
    assert!(matches!(
        Document::parse(
            old.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(())
        ),
        Err(Error::Invalid {
            reason: "NSD attribute type kind",
            ..
        })
    ));
    let b5 = old.replace(
        "id=\"ServiceDependent\"",
        "nsdVersion=\"2017\" nsdRevision=\"B\" nsdRelease=\"5\" id=\"ServiceDependent\"",
    );
    let parsed = Document::parse(b5.as_bytes(), Role::Data, Limits::default(), &mut || Ok(()))?;
    assert!(matches!(
        ng_proto_iec61850::nsd::set::NamespaceSet::resolve(
            [&parsed],
            [],
            Default::default(),
            &mut || Ok(())
        ),
        Err(Error::Unsupported {
            feature: "SCSM type requires an explicit service-namespace realization",
            ..
        })
    ));
    Ok(())
}

/// Actual official source bytes are external; this test never substitutes synthetic definitions.
#[test]
#[ignore = "requires independently downloaded IEC code-component originals with preserved licenses"]
fn official_nsd_components_preserve_complete_types_and_reject_invalid_history(
) -> Result<(), Box<dyn StdError>> {
    let root = PathBuf::from(env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    for part in ["7-2", "7-3"] {
        let path = root.join(format!(
            "IEC_61850-{part}.NSD.2007B3.light/IEC_61850-{part}_2007B3.nsd"
        ));
        let bytes = fs::read(path)?;
        let ns = Document::parse(&bytes, Role::Data, Limits::default(), &mut || Ok(()))?;
        assert_eq!(
            ns.identity()
                .component()
                .ok_or("missing component identity")?
                .namespace
                .id
                .as_ref(),
            format!("IEC 61850-{part}")
        );
        assert_eq!(
            ns.identity()
                .component()
                .ok_or("missing component identity")?
                .namespace
                .revision,
            'B'
        );
        assert_eq!(
            ns.identity()
                .component()
                .ok_or("missing component identity")?
                .release,
            3
        );
        if part == "7-2" {
            let constraint = ns
                .definition(Kind::FunctionalConstraint, "ST", None)
                .ok_or("missing ST")?;
            assert_eq!(constraint.children().count(), 1);
            assert!(constraint
                .children()
                .next()
                .ok_or("missing services")?
                .children()
                .any(|service| service.kind() == Kind::DataSetMemberOf));
        } else {
            let cdc = ns.definition(Kind::Cdc, "SPS", None).ok_or("missing SPS")?;
            assert!(cdc
                .children()
                .any(|field| field.attribute("name") == Some("q")
                    && field.attribute("type") == Some("Quality")));
        }
    }
    let bytes = fs::read(root.join("IEC_61850-7-4.NSD.2007B3.light/IEC_61850-7-4_2007B3.nsd"))?;
    assert!(
        Document::parse(&bytes, Role::Data, Limits::default(), &mut || Ok(())).is_err(),
        "original 7-4 B3 has invalid empty Changes coordinates and must not acquire a grant"
    );
    let mut pinned = Vec::new();
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B4.Light/IEC_61850-{part}_2007B4.nsd"
        )))?;
        let ns = Document::parse(&bytes, Role::Data, Limits::default(), &mut || Ok(()))?;
        assert_eq!(
            ns.identity()
                .component()
                .ok_or("missing component identity")?
                .release,
            4
        );
        pinned.push(ns);
    }
    ng_proto_iec61850::nsd::set::NamespaceSet::resolve(
        &pinned,
        [],
        Default::default(),
        &mut || Ok(()),
    )?;
    let newer = fs::read(root.join("IEC_61850-7-4.NSD.2007B5.Light/IEC_61850-7-4_2007B5.nsd"))?;
    let newer = Document::parse(&newer, Role::Data, Limits::default(), &mut || Ok(()))?;
    assert_eq!(
        newer.format(),
        ng_proto_iec61850::nsd::schema::Format::V2017B5
    );
    assert_eq!(
        newer
            .identity()
            .component()
            .ok_or("missing component identity")?
            .release,
        5
    );
    assert_eq!(
        newer
            .identity()
            .data()
            .ok_or("missing data namespace")?
            .purpose,
        Some(ng_proto_iec61850::nsd::NamespaceType::Basic)
    );
    let qualified = ng_proto_iec61850::nsd::set::NamespaceSet::resolve(
        [&pinned[0], &pinned[1], &newer],
        [],
        Default::default(),
        &mut || Ok(()),
    );
    assert!(
        matches!(
            &qualified,
            Err(Error::Reference {
                reason: "non-parameterized CDC cannot accept an underlying type",
                ..
            })
        ),
        "unexpected B5 qualification against B4 dependency pins: {:?}",
        qualified.err()
    );
    let mut current = Vec::new();
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B5.Light/IEC_61850-{part}_2007B5.nsd"
        )))?;
        let namespace = Document::parse(&bytes, Role::Data, Limits::default(), &mut || Ok(()))?;
        assert_eq!(
            namespace.format(),
            ng_proto_iec61850::nsd::schema::Format::V2017B5
        );
        assert_eq!(
            namespace
                .identity()
                .component()
                .ok_or("missing component identity")?
                .release,
            5
        );
        current.push(namespace);
    }
    let qualified = ng_proto_iec61850::nsd::set::NamespaceSet::resolve(
        &current,
        [],
        Default::default(),
        &mut || Ok(()),
    );
    assert!(
        matches!(
            &qualified,
            Err(Error::Unsupported {
                feature: "SCSM type requires an explicit service-namespace realization",
                ..
            })
        ),
        "unexpected complete B5 qualification: {:?}",
        qualified.err()
    );
    Ok(())
}
