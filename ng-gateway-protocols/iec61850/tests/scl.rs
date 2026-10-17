use ng_proto_iec61850::{
    engineering::{
        selection::{self, FieldPath},
        CountResolution, FunctionalConstraint, GooseSecurity, NodeKind, PathComponent,
        ReportEvidence,
    },
    mms::{codec::ObjectName, report::rcb::Kind},
    scl::{error::Error, Document, Limits, Profile},
};
use std::{fs, hint::black_box, process::Command, time::Instant};

const ENGINEERING: &str = include_str!("fixtures/scl/engineering.scd");

/// A shared template's count belongs to each concrete LN instance.
fn symbolic_fixture() -> String {
    include_str!("fixtures/scl/symbolic.scd")
        .replace("<DAI name=\"numOfHar\"><Val>3</Val></DAI>", "<DAI name=\"numOfHar\"><Val>2</Val></DAI>")
        .replace(
            "          </LN>\n        </LDevice>",
            "          </LN><LN lnClass=\"GGIO\" inst=\"2\" lnType=\"GioType\"><DOI name=\"Vector\"><DAI name=\"numOfHar\"><Val>5</Val></DAI></DOI></LN>\n        </LDevice>",
        )
}

/// Per-instance overrides must not contaminate another use of the same template.
#[test]
fn symbolic_array_counts_resolve_per_instance_before_fcda_bounds(
) -> Result<(), Box<dyn std::error::Error>> {
    let source = symbolic_fixture();
    let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let device = &model.servers()[0].logical_devices[0];
    for (name, count) in [("GGIO1", 2), ("GGIO2", 5)] {
        let node = device.node(name).ok_or("logical node missing")?;
        let array = node
            .object("Vector")
            .ok_or("Vector missing")?
            .child("mag")
            .ok_or("array missing")?;
        assert_eq!(array.array_dimensions[0].count, Some(count));
    }
    assert_eq!(
        device.node("LLN0").ok_or("LN0 missing")?.data_sets[0].members[3]
            .binding()?
            .to_string(),
        "PlantDomain/GGIO1$MX$Vector$mag(1)$f"
    );
    Ok(())
}

/// Missing evidence is neither zero nor a scalar, and cannot admit an indexed point.
#[test]
fn symbolic_unknown_cardinality_remains_evidence_without_runtime_binding(
) -> Result<(), Box<dyn std::error::Error>> {
    let source = symbolic_fixture()
        .replace("<Val>2</Val>", "")
        .replace("<Val>5</Val>", "");
    let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let server = &model.servers()[0];
    let node = server
        .device("PlantDomain")
        .ok_or("device")?
        .node("GGIO1")
        .ok_or("LN")?;
    let axis = &node
        .object("Vector")
        .ok_or("object")?
        .child("mag")
        .ok_or("array")?
        .array_dimensions[0];
    assert_eq!(axis.count, None);
    assert_eq!(
        axis.count_reference.as_ref().ok_or("reference")?.resolution,
        CountResolution::MissingValue
    );
    let path = [
        PathComponent {
            name: "Vector".into(),
            indices: Vec::new(),
        },
        PathComponent {
            name: "mag".into(),
            indices: vec![0],
        },
        PathComponent {
            name: "f".into(),
            indices: Vec::new(),
        },
    ];
    assert!(matches!(
        server.resolve(FieldPath {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            functional_constraint: Some(FunctionalConstraint::Mx),
            path: &path,
        }),
        Err(selection::Error::UnresolvedArray)
    ));
    Ok(())
}

/// A referenced zero remains an empty array and never aliases a scalar or index zero.
#[test]
fn symbolic_zero_is_an_empty_array_with_explicit_origin() -> Result<(), Box<dyn std::error::Error>>
{
    let source = symbolic_fixture()
        .replace(
            "<DAI name=\"numOfHar\"><Val>2</Val></DAI>",
            "<DAI name=\"numOfHar\"><Val>0</Val></DAI>",
        )
        .replace(
            "<SDI name=\"mag\" ix=\"0\"><DAI name=\"f\"><Val>2.5</Val></DAI></SDI>",
            "<SDI name=\"mag\"/>",
        )
        .replace(
            "daName=\"mag(1).f\" fc=\"MX\" ix=\"1\"",
            "daName=\"mag\" fc=\"MX\"",
        );
    let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let node = model.servers()[0]
        .device("PlantDomain")
        .ok_or("device")?
        .node("GGIO1")
        .ok_or("LN")?;
    let array = node
        .object("Vector")
        .ok_or("object")?
        .child("mag")
        .ok_or("array")?;
    assert_eq!(array.array_dimensions.len(), 1);
    assert_eq!(array.array_dimensions[0].count, Some(0));
    assert_eq!(
        array.array_dimensions[0]
            .count_reference
            .as_ref()
            .ok_or("reference")?
            .resolution,
        CountResolution::InstanceOverride
    );
    Ok(())
}

/// Sparse indexed instances include unoverridden defaults in the uniformity witness.
#[test]
fn symbolic_nested_counts_do_not_flatten_nonuniform_indexed_instance_types(
) -> Result<(), Box<dyn std::error::Error>> {
    for (override_value, expected, resolution) in [
        (4, Some(4), CountResolution::TemplateAndInstance),
        (2, None, CountResolution::NonUniformInstances),
    ] {
        let source = symbolic_fixture()
            .replace("<DAType id=\"AnalogueValue\">", "<DAType id=\"AnalogueValue\"><BDA name=\"n\" bType=\"INT32\" valKind=\"RO\"><Val>4</Val></BDA><BDA name=\"inner\" bType=\"FLOAT32\" count=\"n\"/>")
            .replace("<SDI name=\"mag\" ix=\"0\">", &format!("<SDI name=\"mag\" ix=\"0\"><DAI name=\"n\"><Val>{override_value}</Val></DAI>"));
        let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
        let node = model.servers()[0]
            .device("PlantDomain")
            .ok_or("device")?
            .node("GGIO1")
            .ok_or("LN")?;
        let axis = &node
            .object("Vector")
            .ok_or("object")?
            .child("mag")
            .ok_or("array")?
            .child("inner")
            .ok_or("inner")?
            .array_dimensions[0];
        assert_eq!(axis.count, expected);
        assert_eq!(
            axis.count_reference.as_ref().ok_or("reference")?.resolution,
            resolution
        );
    }
    Ok(())
}

/// Complete indexed coverage may override a different default without inventing a uniformity conflict.
#[test]
fn symbolic_complete_indexed_overrides_exclude_unused_template_lengths(
) -> Result<(), Box<dyn std::error::Error>> {
    let source = symbolic_fixture()
        .replace("<DAType id=\"AnalogueValue\">", "<DAType id=\"AnalogueValue\"><BDA name=\"n\" bType=\"INT32\" valKind=\"RO\"><Val>4</Val></BDA><BDA name=\"inner\" bType=\"FLOAT32\" count=\"n\"/>")
        .replace("<SDI name=\"mag\" ix=\"0\">", "<SDI name=\"mag\" ix=\"0\"><DAI name=\"n\"><Val>2</Val></DAI>")
        .replace("<Val>2.5</Val></DAI></SDI></DOI>", "<Val>2.5</Val></DAI></SDI><SDI name=\"mag\" ix=\"1\"><DAI name=\"n\"><Val>2</Val></DAI></SDI></DOI>");
    let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let node = model.servers()[0]
        .device("PlantDomain")
        .ok_or("device")?
        .node("GGIO1")
        .ok_or("LN")?;
    let axis = &node
        .object("Vector")
        .ok_or("object")?
        .child("mag")
        .ok_or("array")?
        .child("inner")
        .ok_or("inner")?
        .array_dimensions[0];
    assert_eq!(axis.count, Some(2));
    assert_eq!(
        axis.count_reference.as_ref().ok_or("reference")?.resolution,
        CountResolution::InstanceOverride
    );
    Ok(())
}

/// Admission uses actual declared instance multiplicity rather than a template-global expansion guess.
#[test]
fn symbolic_expansion_budget_follows_instance_evidence_and_all_supported_part6_formats(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = symbolic_fixture().replace(
        "valKind=\"RO\"><Val>2</Val></DA>",
        "valKind=\"RO\"><Val>2147483647</Val></DA>",
    );
    for source in [
        base.replace(" release=\"4\"", ""),
        base.clone(),
        base.replace(
            "revision=\"B\" release=\"4\"",
            "revision=\"C\" release=\"5\"",
        )
        .replace(
            "<Header id=",
            "<Header uuid=\"9839f03b-c34f-4c97-82b3-b5f2345fdd39\" id=",
        ),
    ] {
        let model = Document::parse(
            source.as_bytes(),
            Limits {
                max_expanded_elements: 100,
                ..Limits::default()
            },
        )?
        .compile()?;
        assert_eq!(model.servers()[0].logical_devices[0].logical_nodes.len(), 3);
    }
    let over_budget = symbolic_fixture().replace(
        "<DAI name=\"numOfHar\"><Val>2</Val></DAI>",
        "<DAI name=\"numOfHar\"><Val>10000</Val></DAI>",
    );
    assert!(matches!(
        Document::parse(
            over_budget.as_bytes(),
            Limits {
                max_expanded_elements: 100,
                ..Limits::default()
            }
        )?
        .compile(),
        Err(Error::LimitExceeded {
            resource: "expanded elements",
            ..
        })
    ));
    Ok(())
}

/// No active setting group is inferred; all available count values remain validated.
#[test]
fn symbolic_setting_group_counts_stay_unknown_and_malformed_references_fail_closed(
) -> Result<(), Box<dyn std::error::Error>> {
    let source = symbolic_fixture()
        .replace("<DAI name=\"numOfHar\"><Val>2</Val></DAI>", "")
        .replace("<DAI name=\"numOfHar\"><Val>5</Val></DAI>", "")
        .replace(
            "<Val>2</Val>",
            "<Val sGroup=\"1\">2</Val><Val sGroup=\"2\">4</Val>",
        );
    let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let node = model.servers()[0]
        .device("PlantDomain")
        .ok_or("device")?
        .node("GGIO1")
        .ok_or("LN")?;
    let axis = &node
        .object("Vector")
        .ok_or("object")?
        .child("mag")
        .ok_or("array")?
        .array_dimensions[0];
    assert_eq!(axis.count, None);
    assert_eq!(
        axis.count_reference.as_ref().ok_or("reference")?.resolution,
        CountResolution::SettingGroupDependent
    );
    for (before, after) in [
        ("count=\"numOfHar\"", "count=\"missing\""),
        ("bType=\"INT32\" fc=\"CF\"", "bType=\"FLOAT32\" fc=\"CF\""),
        (
            "name=\"numOfHar\" bType=",
            "name=\"numOfHar\" count=\"2\" bType=",
        ),
        ("<Val sGroup=\"2\">4</Val>", "<Val sGroup=\"2\">-1</Val>"),
    ] {
        let invalid = source.replace(before, after);
        assert_ne!(invalid, source);
        assert!(
            Document::parse(invalid.as_bytes(), Limits::default())?
                .compile()
                .is_err(),
            "accepted {after}"
        );
    }
    Ok(())
}

/// Measure compiler cost and policy refusal separately; this is not a runtime or target-device capacity claim.
#[test]
#[ignore = "explicit SCL compile capacity evidence"]
fn symbolic_count_compile_capacity_curve() -> Result<(), Box<dyn std::error::Error>> {
    let base = include_str!("fixtures/scl/symbolic.scd");
    let start = base
        .find("          <LN lnClass=\"GGIO\"")
        .ok_or("LN fixture start")?;
    let finish = base[start..]
        .find("          </LN>")
        .ok_or("LN fixture end")?
        + start
        + "          </LN>".len();
    let original = &base[start..finish];
    for count in [100, 1000, 4000, 8000] {
        let instances: String = (1..=count)
            .map(|index| original.replace("inst=\"1\"", &format!("inst=\"{index}\"")))
            .collect();
        let symbolic = format!("{}{}{}", &base[..start], instances, &base[finish..]);
        for (kind, source) in [
            (
                "fixed",
                symbolic.replace("count=\"numOfHar\"", "count=\"3\""),
            ),
            ("symbolic", symbolic),
        ] {
            let mut timings = Vec::new();
            let mut refused = None;
            for _ in 0..5 {
                let began = Instant::now();
                let result = Document::parse(source.as_bytes(), Limits::default())?.compile();
                let elapsed = began.elapsed().as_micros();
                match result {
                    Ok(model) => {
                        assert_eq!(
                            model.servers()[0].logical_devices[0].logical_nodes.len(),
                            count + 1
                        );
                        black_box(model);
                        timings.push(elapsed);
                    }
                    Err(Error::LimitExceeded { resource, limit }) => {
                        refused = Some((resource, limit));
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if let Some((resource, limit)) = refused {
                println!("SCL_COUNT_CURVE kind={kind} lns={count} input_bytes={} refused={resource} limit={limit}", source.len());
            } else {
                timings.sort_unstable();
                println!("SCL_COUNT_CURVE kind={kind} lns={count} input_bytes={} median_parse_compile_us={}", source.len(), timings[timings.len() / 2]);
            }
        }
    }
    Ok(())
}

fn fixture(profile: Profile) -> String {
    match profile {
        Profile::Edition1 => ENGINEERING
            .replace(" version=\"2007\" revision=\"B\" release=\"4\"", "")
            .replace(" ldName=\"PlantDomain\"", "")
            .replace(" ix=\"1\"", "")
            .replace(
                "    <AccessPoint name=\"Monitor\"><ServerAt apName=\"Main\"/></AccessPoint>\n",
                "",
            ),
        Profile::Edition2 => ENGINEERING.replace(" release=\"4\"", ""),
        Profile::Edition2_1 => ENGINEERING.to_owned(),
        Profile::Edition2_2 => ENGINEERING
            .replace(
                "revision=\"B\" release=\"4\"",
                "revision=\"C\" release=\"5\"",
            )
            .replace(
                "<Header id=",
                "<Header uuid=\"9839f03b-c34f-4c97-82b3-b5f2345fdd39\" id=",
            ),
    }
}

#[test]
fn four_published_formats_compile_without_guessing_device_editions(
) -> Result<(), Box<dyn std::error::Error>> {
    for profile in [
        Profile::Edition1,
        Profile::Edition2,
        Profile::Edition2_1,
        Profile::Edition2_2,
    ] {
        let input = fixture(profile);
        let document = Document::parse(input.as_bytes(), Limits::default())?;
        assert_eq!(document.profile(), profile);
        let model = document.compile()?;
        assert_eq!(model.servers().len(), 1);
        let server = &model.servers()[0];
        assert_eq!(server.ied_name.as_deref(), Some("IED1"));
        assert_eq!(
            server.access_points.len(),
            if profile == Profile::Edition1 { 1 } else { 2 }
        );
        let device = &server.logical_devices[0];
        assert_eq!(
            device.domain.as_ref(),
            if profile == Profile::Edition1 {
                "IED1LD0"
            } else {
                "PlantDomain"
            }
        );
        let ln0 = &device.logical_nodes[0];
        assert_eq!(
            ln0.reports
                .iter()
                .map(|report| report.name.as_ref())
                .collect::<Vec<_>>(),
            ["urEvents01", "urEvents02"]
        );
        assert_eq!(ln0.reports[0].kind, Kind::Unbuffered);
        assert_eq!(
            ln0.reports[0]
                .data_set
                .as_ref()
                .map(|set| set.name.as_ref()),
            Some("Events")
        );
        assert_eq!(ln0.reports[0].report_id.as_deref(), Some("DeclaredEvents"));
        assert_eq!(ln0.reports[0].conf_rev, 7);
        assert_eq!(
            ln0.reports[0].triggers.general_interrogation,
            if profile == Profile::Edition1 {
                None
            } else {
                Some(true)
            }
        );
        assert_eq!(
            ln0.reports[0].options.buffer_overflow,
            if profile == Profile::Edition1 {
                None
            } else {
                Some(true)
            }
        );
        assert_eq!(ln0.goose[0].go_id.as_ref(), "StationEvents");
        assert_eq!(
            ln0.goose[0].security,
            if profile == Profile::Edition1 {
                None
            } else {
                Some(GooseSecurity::None)
            }
        );
        assert_eq!(
            ln0.goose[0].fixed_offsets,
            if profile == Profile::Edition1 {
                None
            } else {
                Some(false)
            }
        );
        assert_eq!(
            ln0.goose[0].addresses[0].minimum_time_ms.as_deref(),
            Some("4.125")
        );
        assert_eq!(
            ln0.goose[0].addresses[0]
                .parameters
                .iter()
                .find(|parameter| parameter.kind.as_ref() == "APPID")
                .map(|parameter| parameter.value.as_ref()),
            Some("0001")
        );
    }
    Ok(())
}

#[test]
fn ordered_members_structures_arrays_and_instance_values_preserve_their_semantics(
) -> Result<(), Box<dyn std::error::Error>> {
    let model = Document::parse(ENGINEERING.as_bytes(), Limits::default())?.compile()?;
    let device = &model.servers()[0].logical_devices[0];
    let members = &device.logical_nodes[0].data_sets[0].members;
    assert_eq!(members.len(), 5);
    assert_eq!(members[0].binding()?.item, "GGIO1$ST$Ind$q");
    assert_eq!(members[1].variable, members[2].variable);
    assert_eq!(members[3].binding()?.domain, "PlantDomain");
    assert_eq!(
        members[3].binding()?.to_string(),
        "PlantDomain/GGIO1$MX$Vector$mag(1)$f"
    );
    assert_eq!(members[4].binding()?.item, "GGIO1$ST$Ind");
    assert!(members[4].variable.alternate_access.is_none());
    let gio = &device.logical_nodes[1];
    let array = &gio.objects[1].children[0];
    assert!(matches!(array.kind, NodeKind::Structure));
    assert_eq!(array.array_dimensions[0].count, Some(3));
    assert_eq!(array.children.len(), 1);
    assert_eq!(
        array.children[0].functional_constraint,
        Some(FunctionalConstraint::Mx)
    );
    assert!(array.children[0]
        .change_triggers
        .is_some_and(|triggers| triggers.data_change));
    assert_eq!(array.children[0].default_values[0].lexical.as_ref(), "1.25");
    assert_eq!(gio.instance_values[1].path[1].indices, [0]);
    assert_eq!(gio.instance_values[1].values[0].lexical.as_ref(), "2.5");
    assert_eq!(
        gio.objects[0].children[0].default_values[0]
            .lexical
            .as_ref(),
        "false"
    );
    assert_eq!(gio.instance_values[0].values[0].lexical.as_ref(), "true");
    Ok(())
}

/// Redundant SCL indices identify the same zero-based native array element.
#[test]
fn fcda_matching_path_and_ix_indices_preserve_exact_native_members(
) -> Result<(), Box<dyn std::error::Error>> {
    for profile in [Profile::Edition2, Profile::Edition2_1, Profile::Edition2_2] {
        for index in [0, 1, 2] {
            let input = fixture(profile).replace(
                "daName=\"mag(1).f\" fc=\"MX\" ix=\"1\"",
                &format!("daName=\"mag({index}).f\" fc=\"MX\" ix=\"{index}\""),
            );
            let model = Document::parse(input.as_bytes(), Limits::default())?.compile()?;
            let members =
                &model.servers()[0].logical_devices[0].logical_nodes[0].data_sets[0].members;
            assert_eq!(members.len(), 5);
            assert_eq!(members[1].variable, members[2].variable);
            assert_eq!(
                members[3].binding()?.to_string(),
                format!("PlantDomain/GGIO1$MX$Vector$mag({index})$f")
            );
        }
    }
    Ok(())
}

/// A path selects its array axis explicitly; ix never guesses the target axis.
#[test]
fn fcda_rejects_conflicting_implicit_and_multiple_array_selections(
) -> Result<(), Box<dyn std::error::Error>> {
    for (selection, reason) in [
        (
            "daName=\"mag(0).f\" fc=\"MX\" ix=\"1\"",
            "FCDA ix must match the explicit path array index",
        ),
        (
            "daName=\"mag.f\" fc=\"MX\" ix=\"1\"",
            "FCDA descends through an unselected array",
        ),
        (
            "daName=\"mag\" fc=\"MX\" ix=\"0\"",
            "FCDA ix must match the explicit path array index",
        ),
        (
            "daName=\"mag.f\" fc=\"MX\"",
            "FCDA descends through an unselected array",
        ),
        (
            "daName=\"mag(0).f(1)\" fc=\"MX\"",
            "FCDA selects more than one array element",
        ),
        (
            "daName=\"mag(3).f\" fc=\"MX\" ix=\"3\"",
            "FCDA array index is out of range",
        ),
    ] {
        let input = ENGINEERING
            .replace("daName=\"mag(1).f\" fc=\"MX\" ix=\"1\"", selection)
            .replace("<BDA name=\"f\"", "<BDA count=\"2\" name=\"f\"")
            .replace("<DAI name=\"f\">", "<DAI name=\"f\" ix=\"0\">");
        assert!(
            matches!(
                Document::parse(input.as_bytes(), Limits::default())?.compile(),
                Err(Error::Invalid { reason: actual, .. }) if actual == reason
            ),
            "accepted or misdiagnosed {selection}"
        );
    }
    Ok(())
}

/// An unselected final array remains a complete member, not an inferred element.
#[test]
fn fcda_whole_arrays_and_explicit_element_paths_remain_distinct(
) -> Result<(), Box<dyn std::error::Error>> {
    for (selection, reference) in [
        (
            "daName=\"mag\" fc=\"MX\"",
            "PlantDomain/GGIO1$MX$Vector$mag",
        ),
        (
            "daName=\"mag(0)\" fc=\"MX\"",
            "PlantDomain/GGIO1$MX$Vector$mag(0)",
        ),
        (
            "daName=\"mag(0).f\" fc=\"MX\"",
            "PlantDomain/GGIO1$MX$Vector$mag(0)$f",
        ),
    ] {
        let input = ENGINEERING.replace("daName=\"mag(1).f\" fc=\"MX\" ix=\"1\"", selection);
        let model = Document::parse(input.as_bytes(), Limits::default())?.compile()?;
        let member =
            &model.servers()[0].logical_devices[0].logical_nodes[0].data_sets[0].members[3];
        assert_eq!(member.binding()?.to_string(), reference);
        assert_eq!(
            member.variable.alternate_access.is_none(),
            !selection.contains('(')
        );
    }
    Ok(())
}

/// Object arrays preserve the FCD boundary and component selection below it.
#[test]
fn fcda_subdata_object_arrays_compile_whole_fcd_and_explicit_fcda_elements(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = ENGINEERING
        .replace(
            "<DOType id=\"VectorType\" cdc=\"MV\">",
            "<DOType id=\"VectorType\" cdc=\"MV\"><SDO name=\"phs\" type=\"VectorPhase\" count=\"2\"/>",
        )
        .replace(
            "</DataTypeTemplates>",
            "<DOType id=\"VectorPhase\" cdc=\"MV\"><DA name=\"mag\" bType=\"FLOAT32\" fc=\"MX\"/></DOType></DataTypeTemplates>",
        );
    for (selection, reference) in [
        (
            "doName=\"Vector.phs\" fc=\"MX\"",
            "PlantDomain/GGIO1$MX$Vector$phs",
        ),
        (
            "doName=\"Vector.phs(0)\" fc=\"MX\" ix=\"0\"",
            "PlantDomain/GGIO1$MX$Vector$phs(0)",
        ),
        (
            "doName=\"Vector.phs(1)\" daName=\"mag\" fc=\"MX\" ix=\"1\"",
            "PlantDomain/GGIO1$MX$Vector$phs(1)$mag",
        ),
    ] {
        let input = base.replace(
            "doName=\"Vector\" daName=\"mag(1).f\" fc=\"MX\" ix=\"1\"",
            selection,
        );
        assert_ne!(input, base);
        let model = Document::parse(input.as_bytes(), Limits::default())?.compile()?;
        assert_eq!(
            model.servers()[0].logical_devices[0].logical_nodes[0].data_sets[0].members[3]
                .binding()?
                .to_string(),
            reference
        );
    }
    Ok(())
}

#[test]
fn foreign_names_cannot_masquerade_as_protocol_declarations(
) -> Result<(), Box<dyn std::error::Error>> {
    let input = ENGINEERING
        .replace(
            "<IED name=",
            "<foreign:IED xmlns:foreign=\"urn:foreign\" name=",
        )
        .replace("</IED>", "</foreign:IED>")
        .replace(
            "  <Communication>",
            "  <foreign:Communication xmlns:foreign=\"urn:foreign\">",
        )
        .replace("  </Communication>", "  </foreign:Communication>");
    let model = Document::parse(input.as_bytes(), Limits::default())?.compile()?;
    assert!(model.servers().is_empty());
    let input = ENGINEERING
        .replace(
            "<SCL xmlns=",
            "<s:SCL xmlns:s=\"http://www.iec.ch/61850/2003/SCL\" xmlns=",
        )
        .replace("</SCL>", "</s:SCL>");
    assert_eq!(
        Document::parse(input.as_bytes(), Limits::default())?
            .compile()?
            .servers()
            .len(),
        1
    );
    let input = ENGINEERING.replace(
        "http://www.iec.ch/61850/2003/SCL",
        "http://www.iec.ch/61850/2003/SC&#76;",
    );
    assert_eq!(
        Document::parse(input.as_bytes(), Limits::default())?
            .compile()?
            .servers()
            .len(),
        1
    );
    Ok(())
}

#[test]
fn dtd_external_entities_and_non_xml_entities_are_never_accepted() {
    for input in [
        "<!DOCTYPE SCL SYSTEM 'file:///etc/passwd'><SCL xmlns='http://www.iec.ch/61850/2003/SCL'/>",
        "<!DOCTYPE SCL [<!ENTITY x 'expanded'>]><SCL xmlns='http://www.iec.ch/61850/2003/SCL'>&x;</SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'>&nbsp;</SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' value='&#0;'/>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'>&#xFFFF;</SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' value='&entity;'/>",
    ] { assert!(Document::parse(input.as_bytes(), Limits::default()).is_err(), "{input}"); }
}

#[test]
fn malformed_names_namespace_aliases_and_document_boundaries_fail_closed() {
    for input in [
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><a>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'/><SCL/>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'/><!--bad--comment-->",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' xmlns:a='urn:x' xmlns:b='urn:x' a:x='1' b:x='2'/>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' xmlns:xml='urn:wrong'/>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' xmlns='urn:duplicate'/>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' undeclared:x='1'/>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><a:b:c/></SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><1name/></SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><![CDATA[x]]></SCL>tail",
        " <?xml version='1.0'?><SCL xmlns='http://www.iec.ch/61850/2003/SCL'/>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><x/></SCL><?XML invalid?>",
        "<?xml version='1.0' extra='value'?><SCL xmlns='http://www.iec.ch/61850/2003/SCL'/>",
        "<?xml version='1.0' standalone='maybe'?><SCL xmlns='http://www.iec.ch/61850/2003/SCL'/>",
        "<?xml version='1.0' standalone='yes' encoding='UTF-8'?><SCL xmlns='http://www.iec.ch/61850/2003/SCL'/>",
    ] { assert!(Document::parse(input.as_bytes(), Limits::default()).is_err(), "{input}"); }
}

#[test]
fn unknown_or_partially_declared_profiles_have_no_fallback() {
    for tuple in [
        "version='2003'",
        "version='2007'",
        "version='2007' revision='B' release='3'",
        "version='2007' revision='C'",
        "version='2007' revision='C' release='6'",
    ] {
        let input = format!("<SCL xmlns='http://www.iec.ch/61850/2003/SCL' {tuple}/>");
        assert!(matches!(
            Document::parse(input.as_bytes(), Limits::default()),
            Err(Error::Unsupported {
                feature: "version/revision/release tuple",
                ..
            })
        ));
    }
}

#[test]
fn references_cycles_and_conflicts_reject_the_entire_model(
) -> Result<(), Box<dyn std::error::Error>> {
    for (from, to) in [
        ("type=\"SpsType\"", "type=\"Missing\""),
        ("lnType=\"GioType\"", "lnType=\"ZeroType\""),
        ("<DOType id=\"SpsType\" cdc=\"SPS\">", "<DOType id=\"SpsType\" cdc=\"SPS\"><SDO name=\"cycle\" type=\"SpsType\"/>"),
        ("<DAType id=\"AnalogueValue\">", "<DAType id=\"AnalogueValue\"><BDA name=\"cycle\" bType=\"Struct\" type=\"AnalogueValue\"/>"),
        ("<ServerAt apName=\"Main\"/>", "<ServerAt apName=\"Monitor\"/>"),
        ("cbName=\"events\"", "cbName=\"missing\""),
        ("datSet=\"Events\"", "datSet=\"Missing\""),
        ("daName=\"stVal\" fc=\"ST\"", "daName=\"stVal\" fc=\"CO\""),
        ("fc=\"MX\" ix=\"1\"", "fc=\"MX\" ix=\"3\""),
        ("<SDI name=\"mag\" ix=\"0\">", "<SDI name=\"mag\" ix=\"3\">"),
        ("<Val>true</Val>", "<Val>not-a-boolean</Val>"),
        ("<EnumVal ord=\"2\">", "<EnumVal ord=\"1\">"),
        ("<RptEnabled max=\"2\"/>", "<RptEnabled max=\"0\"/>"),
        ("<ReportControl name=\"urEvents\"", "<ReportControl indexed=\"false\" name=\"urEvents\""),
    ] {
        let input = ENGINEERING.replace(from, to);
        assert!(Document::parse(input.as_bytes(), Limits::default())?.compile().is_err(), "accepted replacement {from} -> {to}");
    }
    Ok(())
}

#[test]
fn every_input_and_compilation_quota_is_enforced() -> Result<(), Box<dyn std::error::Error>> {
    for limits in [
        Limits {
            max_input_bytes: 1,
            ..Limits::default()
        },
        Limits {
            max_events: 4,
            ..Limits::default()
        },
        Limits {
            max_xml_nodes: 4,
            ..Limits::default()
        },
        Limits {
            max_xml_depth: 2,
            ..Limits::default()
        },
        Limits {
            max_token_bytes: 8,
            ..Limits::default()
        },
        Limits {
            max_attributes_per_node: 2,
            ..Limits::default()
        },
        Limits {
            max_decoded_bytes: 4,
            ..Limits::default()
        },
        Limits {
            max_namespace_work: 4,
            ..Limits::default()
        },
    ] {
        assert!(matches!(
            Document::parse(ENGINEERING.as_bytes(), limits),
            Err(Error::LimitExceeded { .. })
        ));
    }
    for limits in [
        Limits {
            max_model_nodes: 1,
            ..Limits::default()
        },
        Limits {
            max_model_bytes: 1,
            ..Limits::default()
        },
        Limits {
            max_type_depth: 1,
            ..Limits::default()
        },
        Limits {
            max_expanded_elements: 1,
            ..Limits::default()
        },
        Limits {
            max_reference_work: 1,
            ..Limits::default()
        },
    ] {
        assert!(matches!(
            Document::parse(ENGINEERING.as_bytes(), limits).and_then(|document| document.compile()),
            Err(Error::LimitExceeded { .. })
        ));
    }
    let input = ENGINEERING.replace("count=\"3\"", "count=\"4294967295\"");
    assert!(matches!(
        Document::parse(input.as_bytes(), Limits::default())?.compile(),
        Err(Error::LimitExceeded {
            resource: "expanded elements",
            ..
        })
    ));
    let input = ENGINEERING.replace(
        "<RptEnabled max=\"2\"/>",
        "<RptEnabled max=\"4294967295\"/>",
    );
    assert!(matches!(
        Document::parse(input.as_bytes(), Limits::default())?.compile(),
        Err(Error::LimitExceeded {
            resource: "expanded elements",
            ..
        })
    ));
    Ok(())
}

#[test]
fn large_ordered_membership_uses_name_indices_and_constant_time_fc_projection(
) -> Result<(), Box<dyn std::error::Error>> {
    let count = 5000;
    let objects: String = (0..count)
        .map(|index| format!("<DO name=\"Ind{index:05}\" type=\"SpsType\"/>"))
        .collect();
    let members: String = (0..count).rev().map(|index| format!("<FCDA ldInst=\"LD0\" lnClass=\"GGIO\" lnInst=\"1\" doName=\"Ind{index:05}\" fc=\"ST\"/>")).collect();
    let source = ENGINEERING
        .replace("<DO name=\"Ind\" type=\"SpsType\"/>", &objects)
        .replace(
            "<DataSet name=\"Events\">",
            &format!("<DataSet name=\"Large\">{members}</DataSet><DataSet name=\"Events\">"),
        )
        .replace("doName=\"Ind\"", "doName=\"Ind00000\"")
        .replace("<DOI name=\"Ind\">", "<DOI name=\"Ind00000\">");
    let limits = Limits {
        max_reference_work: 200_000,
        ..Limits::default()
    };
    let model = Document::parse(source.as_bytes(), limits)?.compile()?;
    let device = model.servers()[0]
        .device("PlantDomain")
        .ok_or("missing device")?;
    let gio = device.node("GGIO1").ok_or("missing LN")?;
    let object = gio.object("Ind04999").ok_or("missing indexed object")?;
    assert!(object.has_constraint(FunctionalConstraint::St));
    assert!(!object.has_constraint(FunctionalConstraint::Co));
    assert!(object.child("q").is_some());
    assert_eq!(gio.objects[0].name.as_ref(), "Ind00000");
    let members = &device.logical_nodes[0].data_sets[0].members;
    assert_eq!(members.len(), count);
    let ObjectName::Domain { item: first, .. } = &members[0].variable.name else {
        return Err("member domain scope lost".into());
    };
    let ObjectName::Domain { item: last, .. } = &members[count - 1].variable.name else {
        return Err("member domain scope lost".into());
    };
    assert_eq!(first, "GGIO1$ST$Ind04999");
    assert_eq!(last, "GGIO1$ST$Ind00000");
    Ok(())
}

#[test]
fn even_unused_template_defaults_are_checked_before_any_model_is_returned(
) -> Result<(), Box<dyn std::error::Error>> {
    let input = ENGINEERING.replace(
        "    <DAType id=\"AnalogueValue\">",
        "    <DOType id=\"Unused\" cdc=\"SPS\"><DA name=\"stVal\" bType=\"BOOLEAN\" fc=\"ST\"><Val>invalid</Val></DA></DOType>\n    <DAType id=\"AnalogueValue\">",
    );
    assert!(matches!(
        Document::parse(input.as_bytes(), Limits::default())?.compile(),
        Err(Error::Invalid {
            reason: "Val does not match the declared data type",
            ..
        })
    ));
    Ok(())
}

#[test]
fn normalized_strings_character_references_and_numeric_profile_values_follow_xsd_semantics(
) -> Result<(), Box<dyn std::error::Error>> {
    let input = ENGINEERING
        .replace("release=\"4\"", "release=\"+04\"")
        .replace("<Val>true</Val>", "<Val>&#116;rue</Val>")
        .replace("<Val>1.25</Val>", "<Val>1.25&#xA;</Val>");
    let document = Document::parse(input.as_bytes(), Limits::default())?;
    assert_eq!(document.profile(), Profile::Edition2_1);
    let model = document.compile()?;
    let gio = &model.servers()[0].logical_devices[0].logical_nodes[1];
    assert_eq!(gio.instance_values[0].values[0].lexical.as_ref(), "true");
    assert_eq!(
        gio.objects[1].children[0].children[0].default_values[0]
            .lexical
            .as_ref(),
        "1.25 "
    );
    Ok(())
}

#[test]
fn report_allocation_and_goose_security_remain_declared_evidence(
) -> Result<(), Box<dyn std::error::Error>> {
    let input = ENGINEERING
        .replace("<RptEnabled max=\"2\"/>", "<RptEnabled max=\"2\"><ClientLN iedName=\"ClientIED\" ldInst=\"ClientLD\" lnClass=\"LLN0\" lnInst=\"\"/></RptEnabled>")
        .replace("<GSEControl name=", "<GSEControl securityEnable=\"Signature\" fixedOffs=\"true\" name=");
    let model = Document::parse(input.as_bytes(), Limits::default())?.compile()?;
    let ln0 = &model.servers()[0].logical_devices[0].logical_nodes[0];
    let ReportEvidence::Declared {
        client: Some(client),
        ..
    } = &ln0.reports[0].evidence
    else {
        return Err("missing declared client evidence".into());
    };
    assert_eq!(client.ied_name.as_ref(), "ClientIED");
    assert_eq!(client.logical_node.as_ref(), "LLN0");
    assert!(matches!(
        &ln0.reports[1].evidence,
        ReportEvidence::Declared { client: None, .. }
    ));
    assert_eq!(ln0.goose[0].security, Some(GooseSecurity::Signature));
    assert_eq!(ln0.goose[0].fixed_offsets, Some(true));
    Ok(())
}

#[test]
fn namespace_reuse_cannot_amplify_work_outside_the_decoded_byte_quota() {
    let namespace = "x".repeat(2048);
    let input = format!("<SCL xmlns='http://www.iec.ch/61850/2003/SCL' xmlns:v='urn:{namespace}'>")
        + &"<Private type='test' v:attribute='1'/>".repeat(32)
        + "</SCL>";
    let limits = Limits {
        max_input_bytes: 8192,
        max_decoded_bytes: 8192,
        ..Limits::default()
    };
    assert!(input.len() < limits.max_input_bytes);
    assert!(matches!(
        Document::parse(input.as_bytes(), limits),
        Err(Error::LimitExceeded {
            resource: "decoded bytes",
            ..
        })
    ));
}

#[test]
fn truncations_and_bounded_byte_mutations_never_escape_the_parser_contract() {
    let limits = Limits {
        max_model_nodes: 256,
        max_events: 2048,
        ..Limits::default()
    };
    for end in 0..ENGINEERING.len() {
        if let Ok(document) = Document::parse(&ENGINEERING.as_bytes()[..end], limits) {
            let _ = document.compile();
        }
    }
    for position in (0..ENGINEERING.len()).step_by(17) {
        for byte in [0, b'<', b'>', b'&', b'\'', b'"', b'/', b':', 0xff] {
            let mut mutated = ENGINEERING.as_bytes().to_vec();
            mutated[position] = byte;
            if let Ok(document) = Document::parse(&mutated, limits) {
                let _ = document.compile();
            }
        }
    }
}

#[test]
#[ignore = "requires an explicitly selected external xmllint executable"]
fn independent_xsd_validator_checks_all_four_formats_and_cross_format_rejection(
) -> Result<(), Box<dyn std::error::Error>> {
    let validator = std::env::var("NG_IEC61850_SCL_XSD_VALIDATOR")?;
    let temporary = tempfile::tempdir()?;
    let profiles = [
        Profile::Edition1,
        Profile::Edition2,
        Profile::Edition2_1,
        Profile::Edition2_2,
    ];
    let mut schemas = Vec::new();
    let mut inputs = Vec::new();
    for (index, profile) in profiles.iter().copied().enumerate() {
        let directory = temporary.path().join(index.to_string());
        fs::create_dir(&directory)?;
        for file in profile.schema().files {
            fs::write(directory.join(file.name), file.bytes)?;
        }
        fs::write(directory.join("LICENSE.txt"), profile.schema().license)?;
        let input = directory.join("engineering.scd");
        fs::write(&input, fixture(profile))?;
        schemas.push(directory.join("SCL.xsd"));
        inputs.push(input);
    }
    for (schema_index, schema) in schemas.iter().enumerate() {
        for (input_index, input) in inputs.iter().enumerate() {
            let output = Command::new(&validator)
                .args(["--nonet", "--noout", "--schema"])
                .arg(schema)
                .arg(input)
                .output()?;
            assert_eq!(
                output.status.success(),
                schema_index == input_index,
                "schema {:?}, input {:?}: {}",
                profiles[schema_index],
                profiles[input_index],
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    let symbolic = symbolic_fixture();
    for (index, source) in [
        symbolic.replace(" release=\"4\"", ""),
        symbolic.clone(),
        symbolic
            .replace(
                "revision=\"B\" release=\"4\"",
                "revision=\"C\" release=\"5\"",
            )
            .replace(
                "<Header id=",
                "<Header uuid=\"9839f03b-c34f-4c97-82b3-b5f2345fdd39\" id=",
            ),
    ]
    .into_iter()
    .enumerate()
    {
        let input = temporary.path().join(format!("symbolic-{index}.scd"));
        fs::write(&input, source)?;
        let output = Command::new(&validator)
            .args(["--nonet", "--noout", "--schema"])
            .arg(&schemas[index + 1])
            .arg(&input)
            .output()?;
        assert!(
            output.status.success(),
            "symbolic profile: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// A tDO never owns array count, including zero and unused template declarations.
#[test]
fn top_level_do_counts_are_rejected_in_every_admitted_scl_edition(
) -> Result<(), Box<dyn std::error::Error>> {
    for profile in [
        Profile::Edition1,
        Profile::Edition2,
        Profile::Edition2_1,
        Profile::Edition2_2,
    ] {
        let original = fixture(profile);
        Document::parse(original.as_bytes(), Limits::default())?.compile()?;
        for count in ["0", "2", "numOfHar"] {
            for field in [
                format!("<DO name=\"Ind\" type=\"SpsType\" count=\"{count}\"/>"),
                format!("<DO name=\"Ind\" type=\"SpsType\"/></LNodeType><LNodeType id=\"UnusedType\" lnClass=\"GGIO\"><DO name=\"Unused\" type=\"SpsType\" count=\"{count}\"/>"),
            ] {
                let xml = original.replace("<DO name=\"Ind\" type=\"SpsType\"/>", &field);
                let result = Document::parse(xml.as_bytes(), Limits::default())?.compile();
                assert!(matches!(&result,
                    Err(Error::Invalid { reason: "top-level DO cannot declare count", .. })),
                    "profile={profile:?}, count={count:?}, actual={:?}", result.err());
            }
        }
    }
    Ok(())
}

/// SDO arrays were added after the 2003 grammar; even explicit zero is not a 2003 attribute.
#[test]
fn sdo_count_is_edition_specific_even_in_unused_templates() -> Result<(), Box<dyn std::error::Error>>
{
    for profile in [
        Profile::Edition1,
        Profile::Edition2,
        Profile::Edition2_1,
        Profile::Edition2_2,
    ] {
        for count in [None, Some("0"), Some("2")] {
            let attribute = count.map_or(String::new(), |count| format!(" count=\"{count}\""));
            let xml = fixture(profile).replacen("<DAType ", &format!("<DOType id=\"UnusedParent\" cdc=\"SPS\"><SDO name=\"sub\" type=\"SpsType\"{attribute}/></DOType><DAType "), 1);
            let result = Document::parse(xml.as_bytes(), Limits::default())?.compile();
            if profile == Profile::Edition1 && count.is_some() {
                assert!(matches!(
                    result,
                    Err(Error::Unsupported {
                        feature: "SDO count in Edition 1 SCL",
                        ..
                    })
                ));
            } else {
                result?;
            }
        }
    }
    Ok(())
}
