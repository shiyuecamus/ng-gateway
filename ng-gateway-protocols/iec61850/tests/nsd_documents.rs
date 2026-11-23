//! Original data/service/applicability roles and exact grammar coordinates never grant authority.

use ng_proto_iec61850::nsd::{
    schema::Format, Document, Error, Identity, Kind, Limits, PublicationStage, Role,
};
use std::{env, error::Error as StdError, fs, path::PathBuf};

const FORMAT: &str =
    r#"xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6""#;

#[test]
fn roles_have_distinct_identity_owners_and_reject_root_substitution(
) -> Result<(), Box<dyn StdError>> {
    let service = format!(
        r#"<ServiceNS {FORMAT} id="Mapping" version="2003" release="4"><ServiceConstructedAttributes><ServiceConstructedAttribute name="Oper" typeKindParameterized="true"><SubDataAttribute name="ctlVal" typeKind="undefined"/></ServiceConstructedAttribute></ServiceConstructedAttributes></ServiceNS>"#
    );
    let parsed = Document::parse(
        service.as_bytes(),
        Role::Service,
        Limits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        matches!(parsed.identity(), Identity::Service(component) if component.namespace.version == 2003 && component.release == 4)
    );
    assert!(parsed.identity().data().is_none());
    assert!(Document::parse(
        service.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(())
    )
    .is_err());
    let application = format!(
        r#"<ApplicableServiceNS {FORMAT} version="2" date="2025-04-28T12:00:00Z"><ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Core" version="2007" revision="B" release="5"/><AppliesTo id="Core" version="2007" revision="B" release="6"/></ServiceNsUsage></ApplicableServiceNS>"#
    );
    let parsed = Document::parse(
        application.as_bytes(),
        Role::Applicability,
        Limits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        matches!(parsed.identity(), Identity::Applicability(identity) if identity.version == 2 && identity.date.as_ref() == "2025-04-28T12:00:00Z")
    );
    assert!(parsed.identity().component().is_none());
    let root = parsed.root();
    let usage = root.children().next().ok_or("missing usage")?;
    assert_eq!(usage.reference().ok_or("missing reference")?.release, None);
    let releases: Vec<_> = usage
        .children()
        .map(|entry| entry.reference().and_then(|reference| reference.release))
        .collect();
    assert_eq!(releases, [Some(5), Some(6)]);
    let duplicate = application.replace("release=\"6\"", "release=\"5\"");
    assert!(matches!(
        Document::parse(
            duplicate.as_bytes(),
            Role::Applicability,
            Limits::default(),
            &mut || Ok(())
        ),
        Err(Error::Duplicate { .. })
    ));
    Ok(())
}

#[test]
fn b6_publication_stages_do_not_widen_earlier_grammars() -> Result<(), Box<dyn StdError>> {
    let original = format!(r#"<NS {FORMAT} id="Core" version="2007" publicationStage="draftIS"/>"#);
    let parsed = Document::parse(
        original.as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(parsed.format(), Format::V2017B6);
    assert_eq!(
        parsed
            .identity()
            .component()
            .ok_or("missing component")?
            .publication_stage,
        PublicationStage::DraftIs
    );
    for changed in [
        original.replace("nsdRelease=\"6\"", "nsdRelease=\"5\""),
        original.replace("nsdVersion=\"2017\" nsdRevision=\"B\" nsdRelease=\"6\"", ""),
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

#[test]
#[ignore = "requires independently downloaded unmodified IEC core and service originals"]
fn official_b6_data_service_and_applicability_originals_keep_their_exact_roles(
) -> Result<(), Box<dyn StdError>> {
    let root = PathBuf::from(env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B6.Light/IEC_61850-{part}_2007B6.nsd"
        )))?;
        let default_limits = Limits::default();
        let limits = if part == "7-4" {
            // The complete logical-node original needs the same explicit work
            // profile exercised by the host's engineering admission test.
            assert!(matches!(
                Document::parse(&bytes, Role::Data, default_limits, &mut || Ok(())),
                Err(Error::Capacity {
                    resource: "semantic work",
                    limit,
                }) if limit == default_limits.max_work
            ));
            Limits {
                max_work: 2 * 1024 * 1024,
                ..default_limits
            }
        } else {
            default_limits
        };
        let parsed = Document::parse(&bytes, Role::Data, limits, &mut || Ok(()))?;
        assert_eq!(parsed.format(), Format::V2017B6);
        assert_eq!(
            parsed
                .identity()
                .component()
                .ok_or("missing data component")?
                .release,
            6
        );
    }
    let base = root.join("IEC_61850-8-1.NSD.2003A4.Light");
    let bytes = fs::read(base.join("IEC_61850-8-1_2003A4.snsd"))?;
    let service = Document::parse(&bytes, Role::Service, Limits::default(), &mut || Ok(()))?;
    let realization = service
        .definition(Kind::ServiceTypeRealization, "PhyComAddrL2", None)
        .ok_or("missing realization")?;
    assert_eq!(realization.attribute("realize"), Some("PhyComAddr"));
    assert_eq!(realization.children().count(), 4);
    let bytes = fs::read(base.join("ApplicableServiceNS.AppNS"))?;
    let application = Document::parse(&bytes, Role::Applicability, Limits::default(), &mut || {
        Ok(())
    })?;
    assert!(
        matches!(application.identity(), Identity::Applicability(identity) if identity.version == 2)
    );
    assert!(application.identity().component().is_none());
    Ok(())
}
