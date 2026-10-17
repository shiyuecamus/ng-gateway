//! Namespace declarations retain original concrete values without granting runtime identity.

use ng_proto_iec61850::{
    engineering::{
        namespace::{coverage, Limits, Origin, Resolution, Selection},
        observation::{Fcd, Input, Limits as ObservationLimits},
        FunctionalConstraint, Model, PathComponent, ValueKind,
    },
    error::ProtocolError,
    mms::codec::{TypeComponent, TypeSpecification},
    scl::{Document, Limits as SclLimits},
};
use std::{borrow::Cow, env, error::Error, fs, process::Command};

/// Actual SCL syntax provides complete template and concrete instance declarations.
fn source(override_value: &str, metadata: &str) -> Result<String, Box<dyn Error>> {
    let source = std::str::from_utf8(include_bytes!("fixtures/scl/engineering.scd"))?
        .replace(r#"<DO name="Mod" type="ModeType"/>"#, r#"<DO name="Mod" type="ModeType"/><DO name="NamPlt" type="PlateType"/>"#)
        .replace(r#"<DO name="Ind" type="SpsType"/>"#, r#"<DO name="Ind" type="SpsType"/><DO name="NamPlt" type="PlateType"/>"#)
        .replace("<DOI name=\"Ind\"><DAI name=\"stVal\"><Val>true</Val></DAI></DOI>", &format!(r#"<DOI name="Ind"><DAI name="stVal"><Val>true</Val></DAI>{override_value}</DOI>"#))
        .replace("<DA name=\"t\" fc=\"ST\" bType=\"Timestamp\"/>", metadata)
        .replacen("<DAType", r#"<DOType id="PlateType" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>Base:2007A</Val></DA><DA name="lnNs" fc="EX" bType="VisString255"><Val>LN:2007B</Val></DA></DOType><DAType"#, 1);
    Ok(source)
}

/// When the existing qualification gate selects xmllint, validate the complete pinned include graph.
fn compile_fixture(xml: &str, limits: SclLimits) -> Result<Model, Box<dyn Error>> {
    let document = Document::parse(xml.as_bytes(), limits)?;
    if let Some(validator) = env::var_os("NG_IEC61850_SCL_XSD_VALIDATOR") {
        let temporary = tempfile::tempdir()?;
        for file in document.profile().schema().files {
            fs::write(temporary.path().join(file.name), file.bytes)?;
        }
        let source = temporary.path().join("namespace.scd");
        fs::write(&source, xml)?;
        let output = Command::new(validator)
            .args(["--nonet", "--noout", "--schema"])
            .arg(temporary.path().join("SCL.xsd"))
            .arg(&source)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "namespace fixture violates its pinned SCL schema: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
    }
    Ok(document.compile()?)
}

/// Compile the original fixture through the canonical bounded SCL compiler.
fn declaration(override_value: &str, metadata: &str) -> Result<Model, Box<dyn Error>> {
    compile_fixture(&source(override_value, metadata)?, SclLimits::default())
}

const METADATA: &str = r#"<DA name="t" fc="ST" bType="Timestamp"/><DA name="dataNs" fc="EX" bType="VisString255"><Val>Data:2007B</Val></DA><DA name="cdcNs" fc="EX" bType="VisString255"><Val>CDC:2007A</Val></DA>"#;

/// Uniform templates remain compact even when the declared native array contains a million slots.
#[test]
fn complete_coverage_retains_templates_and_joint_overrides_without_expanding_arrays(
) -> Result<(), Box<dyn Error>> {
    let mut costs = Vec::new();
    for count in [2, 1_000_000] {
        let xml = source(
            r#"<SDI name="sub" ix="0"><DAI name="dataNs"><Val>Element:2020A</Val></DAI><DAI name="cdcNs"/></SDI>"#,
            METADATA,
        )?
        .replace(r#"<DOType id="SpsType" cdc="SPS">"#,
            &format!(r#"<DOType id="SpsType" cdc="SPS"><SDO name="sub" type="ChildType" count="{count}"/>"#))
        .replacen("<DAType", r#"<DOType id="ChildType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Default:2007B</Val></DA><DA name="cdcNs" fc="EX" bType="VisString255"><Val>CDC:2007A</Val></DA></DOType><DAType"#, 1);
        let model = compile_fixture(
            &xml,
            SclLimits {
                max_expanded_elements: 8_000_000,
                ..SclLimits::default()
            },
        )?;
        let result = model.servers()[0].namespace_coverage(
            coverage::Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: "Ind",
            },
            &[],
            coverage::Limits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(result.entries().len(), 3);
        assert_eq!(result.entries()[1].path.len(), 2);
        assert_eq!(
            result.entries()[1].path[1].array_dimensions[0].count,
            Some(count)
        );
        assert!(matches!(result.entries()[1].position,
            coverage::Position::Template { remaining_instances: Some(remaining) } if remaining == u64::from(count - 1)));
        let instance = &result.entries()[2];
        assert!(
            matches!(instance.position, coverage::Position::Instance { path, bounds_known: true }
            if path[1].indices == [0])
        );
        assert_eq!(
            instance.declarations.data.values[0].lexical.as_ref(),
            "Element:2020A"
        );
        assert!(matches!(
            instance.declarations.data.origin,
            Some(Origin::Instance(_))
        ));
        assert_eq!(
            instance.declarations.cdc.values[0].lexical.as_ref(),
            "CDC:2007A"
        );
        assert!(matches!(
            instance.declarations.cdc.origin,
            Some(Origin::Template(_))
        ));
        costs.push((result.work_used, result.reserved_bytes));
    }
    assert_eq!(costs[0], costs[1]);
    Ok(())
}

/// Template applicability uses complete distinct source positions rather than the number of DAIs.
#[test]
fn covered_scalar_and_array_defaults_remain_visible_without_false_active_instances(
) -> Result<(), Box<dyn Error>> {
    let xml = source(
        r#"<DAI name="dataNs"><Val>ActualRoot:2020A</Val></DAI><SDI name="sub" ix="0"><DAI name="dataNs"><Val>Zero:2020A</Val></DAI><DAI name="cdcNs"/></SDI><SDI name="sub" ix="1"><DAI name="dataNs"/></SDI>"#,
        METADATA,
    )?
    .replace(r#"<DOType id="SpsType" cdc="SPS">"#, r#"<DOType id="SpsType" cdc="SPS"><SDO name="sub" type="ChildType" count="2"/>"#)
    .replacen("<DAType", r#"<DOType id="ChildType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Default:2007B</Val></DA><DA name="cdcNs" fc="EX" bType="VisString255"><Val>CDC:2007A</Val></DA></DOType><DAType"#, 1);
    let model = compile_fixture(&xml, SclLimits::default())?;
    let result = model.servers()[0].namespace_coverage(
        coverage::Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: "Ind",
        },
        &[],
        coverage::Limits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(result.entries().len(), 5);
    for template in &result.entries()[..2] {
        assert!(matches!(
            template.position,
            coverage::Position::Template {
                remaining_instances: Some(0)
            }
        ));
    }
    assert_eq!(
        result.root().data.values[0].lexical.as_ref(),
        "ActualRoot:2020A"
    );
    assert_eq!(
        result.entries()[0].declarations.data.values[0]
            .lexical
            .as_ref(),
        "Data:2007B"
    );
    assert_eq!(
        result.entries()[4].declarations.data.values[0]
            .lexical
            .as_ref(),
        "Default:2007B"
    );
    assert!(matches!(
        result.entries()[4].declarations.data.origin,
        Some(Origin::Template(_))
    ));
    Ok(())
}

/// Unknown and empty symbolic scopes retain source evidence under exact bytes/work/cancellation.
#[test]
fn complete_coverage_preserves_unknown_zero_bounds_and_the_joined_admission_envelope(
) -> Result<(), Box<dyn Error>> {
    for (values, remaining) in [("<Val>0</Val>", Some(0)), ("", None)] {
        let xml = source("", METADATA)?
            .replace(r#"<DOType id="SpsType" cdc="SPS">"#,
                &format!(r#"<DOType id="SpsType" cdc="SPS"><SDO name="sub" type="ChildType" count="width"/><DA name="width" fc="CF" bType="INT32">{values}</DA>"#))
            .replacen("<DAType", r#"<DOType id="ChildType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Default:2007B</Val></DA></DOType><DAType"#, 1);
        let model = compile_fixture(&xml, SclLimits::default())?;
        let query = || coverage::Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: "Ind",
        };
        let mut calls = 0;
        let result = model.servers()[0].namespace_coverage(
            query(),
            &[],
            coverage::Limits::default(),
            &mut || {
                calls += 1;
                Ok(())
            },
        )?;
        assert_eq!(result.entries().len(), 2);
        assert!(matches!(result.entries()[1].position,
            coverage::Position::Template { remaining_instances } if remaining_instances == remaining));
        for limits in [
            coverage::Limits {
                max_work: result.work_used - 1,
                ..coverage::Limits::default()
            },
            coverage::Limits {
                max_bytes: result.reserved_bytes - 1,
                ..coverage::Limits::default()
            },
            coverage::Limits {
                max_depth: 2,
                ..coverage::Limits::default()
            },
        ] {
            assert!(matches!(
                model.servers()[0].namespace_coverage(query(), &[], limits, &mut || Ok(())),
                Err(ProtocolError::LimitExceeded { .. })
            ));
        }
        let mut now = 0;
        assert!(matches!(
            model.servers()[0].namespace_coverage(
                query(),
                &[],
                coverage::Limits::default(),
                &mut || {
                    now += 1;
                    if now == calls {
                        Err(ProtocolError::Cancelled)
                    } else {
                        Ok(())
                    }
                }
            ),
            Err(ProtocolError::Cancelled)
        ));
    }
    Ok(())
}

/// Namespace metadata has an exact EX contract, independent of generic description strings.
#[test]
fn every_namespace_attribute_requires_ex_on_the_complete_declared_graph(
) -> Result<(), Box<dyn Error>> {
    let path = object_path();
    for attribute in ["ldNs", "lnNs", "dataNs", "cdcNs"] {
        for constraint in FunctionalConstraint::ALL {
            let xml = source("", METADATA)?.replace(
                &format!(r#"name="{attribute}" fc="EX""#),
                &format!(r#"name="{attribute}" fc="{constraint}""#),
            );
            let model = compile_fixture(&xml, SclLimits::default())?;
            let result = model.servers()[0].namespace_declarations(
                Selection {
                    domain: "PlantDomain",
                    logical_node: "GGIO1",
                    object: &path,
                },
                Limits::default(),
                &mut || Ok(()),
            );
            if constraint == FunctionalConstraint::Ex {
                let result = result?;
                for field in [&result.ld, &result.ln, &result.data, &result.cdc] {
                    assert!(matches!(field.resolution, Resolution::Unique(_)));
                }
            } else {
                assert!(
                    matches!(
                        result,
                        Err(ProtocolError::InvalidValue(
                            "namespace attribute requires Functional Constraint EX"
                        ))
                    ),
                    "{attribute}/{constraint}"
                );
            }
        }
    }
    Ok(())
}

/// Concrete SDO array positions select independent DAI values without expanding namespace metadata.
#[test]
fn indexed_and_nested_object_namespaces_keep_their_concrete_scope() -> Result<(), Box<dyn Error>> {
    let xml = source(
        r#"<SDI name="sub" ix="0"><DAI name="dataNs"><Val>ElementZero:2020A</Val></DAI></SDI>"#,
        METADATA,
    )?
    .replace(r#"<DOType id="SpsType" cdc="SPS">"#,
        r#"<DOType id="SpsType" cdc="SPS"><SDO name="sub" type="ChildType" count="2"/>"#)
    .replacen("<DAType", r#"<DOType id="ChildType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Data:2007B</Val></DA></DOType><DAType"#, 1);
    let model = compile_fixture(&xml, SclLimits::default())?;
    for (index, expected) in [(0, "ElementZero:2020A"), (1, "Data:2007B")] {
        let path = [
            PathComponent {
                name: "Ind".into(),
                indices: Vec::new(),
            },
            PathComponent {
                name: "sub".into(),
                indices: vec![index],
            },
        ];
        let result = model.servers()[0].namespace_declarations(
            Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &path,
            },
            Limits::default(),
            &mut || Ok(()),
        )?;
        let Resolution::Unique(value) = result.data.resolution else {
            return Err("indexed namespace unresolved".into());
        };
        assert_eq!(value.lexical.as_ref(), expected);
        assert_eq!(result.object_depth, 2);
    }
    let xml = source(r#"<SDI name="sub"><DAI name="dataNs"><Val>Child:2020B</Val></DAI></SDI>"#, METADATA)?
        .replace(r#"<DOType id="SpsType" cdc="SPS">"#, r#"<DOType id="SpsType" cdc="SPS"><SDO name="sub" type="ChildType"/>"#)
        .replacen("<DAType", r#"<DOType id="ChildType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>ChildDefault:2007A</Val></DA></DOType><DAType"#, 1);
    let model = compile_fixture(&xml, SclLimits::default())?;
    let path = [
        PathComponent {
            name: "Ind".into(),
            indices: Vec::new(),
        },
        PathComponent {
            name: "sub".into(),
            indices: Vec::new(),
        },
    ];
    let result = model.servers()[0].namespace_declarations(
        Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: &path,
        },
        Limits::default(),
        &mut || Ok(()),
    )?;
    let Resolution::Unique(value) = result.data.resolution else {
        return Err("child namespace unresolved".into());
    };
    assert_eq!(value.lexical.as_ref(), "Child:2020B");
    assert!(matches!(result.cdc.resolution, Resolution::Absent));
    Ok(())
}

/// Each independent SDO axis retains exact values and rejects incomplete or unresolved positions.
#[test]
fn nested_array_axes_preserve_empty_overrides_grouped_values_and_symbolic_bounds(
) -> Result<(), Box<dyn Error>> {
    let xml = source(
        r#"<SDI name="outer" ix="0"><SDI name="inner" ix="0"><DAI name="dataNs"/></SDI><SDI name="inner" ix="1"><DAI name="dataNs"><Val>Element:2020A</Val></DAI></SDI></SDI><SDI name="outer" ix="1"><SDI name="inner" ix="1"><DAI name="dataNs"><Val sGroup="1">One:2020A</Val><Val sGroup="2">Two:2020A</Val></DAI></SDI></SDI>"#,
        METADATA,
    )?
    .replace(
        r#"<DOType id="SpsType" cdc="SPS">"#,
        r#"<DOType id="SpsType" cdc="SPS"><SDO name="outer" type="OuterType" count="2"/>"#,
    )
    .replacen("<DAType", r#"<DOType id="OuterType" cdc="SPS"><SDO name="inner" type="InnerType" count="width"/><DA name="width" fc="CF" bType="INT32"><Val>3</Val></DA></DOType><DOType id="InnerType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Default:2007A</Val></DA><DA name="cdcNs" fc="EX" bType="VisString255"><Val>CDC:2007A</Val></DA></DOType><DAType"#, 1);
    let model = compile_fixture(&xml, SclLimits::default())?;
    let path = |outer, inner| {
        [
            PathComponent {
                name: "Ind".into(),
                indices: Vec::new(),
            },
            PathComponent {
                name: "outer".into(),
                indices: vec![outer],
            },
            PathComponent {
                name: "inner".into(),
                indices: vec![inner],
            },
        ]
    };
    for outer in 0..2 {
        for inner in 0..3 {
            let path = path(outer, inner);
            let result = model.servers()[0].namespace_declarations(
                Selection {
                    domain: "PlantDomain",
                    logical_node: "GGIO1",
                    object: &path,
                },
                Limits::default(),
                &mut || Ok(()),
            )?;
            assert_eq!(result.object_depth, 3);
            assert_eq!(result.object.array_dimensions[0].count, Some(3));
            assert_eq!(result.cdc.values[0].lexical.as_ref(), "CDC:2007A");
            assert!(matches!(result.cdc.origin, Some(Origin::Template(_))));
            if (outer, inner) == (1, 1) {
                assert!(matches!(
                    result.data.resolution,
                    Resolution::SettingGroupRequired
                ));
                assert!(matches!(result.data.origin, Some(Origin::Instance(_))));
                assert_eq!(result.data.values.len(), 2);
            } else {
                let Resolution::Unique(value) = result.data.resolution else {
                    return Err("concrete array namespace must have one original value".into());
                };
                let overridden = (outer, inner) == (0, 1);
                assert_eq!(
                    value.lexical.as_ref(),
                    if overridden {
                        "Element:2020A"
                    } else {
                        "Default:2007A"
                    }
                );
                assert_eq!(
                    matches!(result.data.origin, Some(Origin::Instance(_))),
                    overridden
                );
            }
        }
    }
    let mut incomplete = path(0, 1);
    incomplete[1].indices.clear();
    for path in [incomplete, path(2, 0), path(0, 3)] {
        assert!(matches!(
            model.servers()[0].namespace_declarations(
                Selection {
                    domain: "PlantDomain",
                    logical_node: "GGIO1",
                    object: &path
                },
                Limits::default(),
                &mut || Ok(()),
            ),
            Err(ProtocolError::InvalidValue(_))
        ));
    }
    let path = path(0, 1);
    for value in ["0", "<Val sGroup=\"1\">3</Val><Val sGroup=\"2\">4</Val>"] {
        let replacement = if value == "0" { "<Val>0</Val>" } else { value };
        // Remove explicit DAI positions so zero/unknown bounds remain legal declaration evidence.
        let xml = xml.replace("<Val>3</Val>", replacement);
        let start = xml.find(r#"<DOI name="Ind">"#).ok_or("Ind DOI")?;
        let end = start + xml[start..].find("</DOI>").ok_or("Ind DOI end")? + "</DOI>".len();
        let mut xml = xml;
        xml.replace_range(start..end, "");
        let model = compile_fixture(&xml, SclLimits::default())?;
        assert!(matches!(
            model.servers()[0].namespace_declarations(
                Selection {
                    domain: "PlantDomain",
                    logical_node: "GGIO1",
                    object: &path
                },
                Limits::default(),
                &mut || Ok(()),
            ),
            Err(ProtocolError::InvalidValue(_))
        ));
    }
    Ok(())
}

/// Namespace nameplate identity is independently declared, never inferred from the DO name.
#[test]
fn array_or_wrong_cdc_nameplates_do_not_establish_a_concrete_namespace(
) -> Result<(), Box<dyn Error>> {
    for xml in [
        source("", METADATA)?.replace(
            r#"<DA name="lnNs" fc="EX" bType="VisString255">"#,
            r#"<DA name="lnNs" fc="EX" bType="VisString255" count="2">"#,
        ),
        source("", METADATA)?.replace(
            r#"<DOType id="PlateType" cdc="LPL">"#,
            r#"<DOType id="PlateType" cdc="SPS">"#,
        ),
    ] {
        let model = compile_fixture(&xml, SclLimits::default())?;
        let path = object_path();
        assert!(matches!(
            model.servers()[0].namespace_declarations(
                Selection {
                    domain: "PlantDomain",
                    logical_node: "GGIO1",
                    object: &path
                },
                Limits::default(),
                &mut || Ok(())
            ),
            Err(ProtocolError::InvalidValue(_))
        ));
    }
    Ok(())
}

/// Complete concrete indices remain borrowed, rather than expanding a namespace array.
fn object_path() -> [PathComponent; 1] {
    [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }]
}

#[test]
fn template_and_instance_namespace_values_retain_distinct_original_owners(
) -> Result<(), Box<dyn Error>> {
    let model = declaration(
        r#"<DAI name="dataNs" valKind="Conf"><Val>Private:2020A</Val></DAI><DAI name="cdcNs" valKind="RO"/>"#,
        METADATA,
    )?;
    let path = object_path();
    let result = model.servers()[0].namespace_declarations(
        Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: &path,
        },
        Limits::default(),
        &mut || Ok(()),
    )?;
    for (attribute, expected) in [
        (&result.ld, "Base:2007A"),
        (&result.ln, "LN:2007B"),
        (&result.data, "Private:2020A"),
        (&result.cdc, "CDC:2007A"),
    ] {
        let Resolution::Unique(value) = attribute.resolution else {
            return Err("namespace declaration not unique".into());
        };
        assert_eq!(value.lexical.as_ref(), expected);
    }
    assert!(matches!(result.data.origin, Some(Origin::Instance(_))));
    assert!(matches!(result.cdc.origin, Some(Origin::Template(_))));
    assert_eq!(result.data.value_kind, Some(ValueKind::Configuration));
    assert_eq!(result.cdc.value_kind, Some(ValueKind::ReadOnly));
    assert!(std::ptr::eq(
        result.object,
        model.servers()[0].logical_devices[0]
            .node("GGIO1")
            .ok_or("LN")?
            .object("Ind")
            .ok_or("DO")?
    ));
    Ok(())
}

#[test]
fn missing_unspecified_and_grouped_values_do_not_choose_a_default() -> Result<(), Box<dyn Error>> {
    for (metadata, expected) in [
        (r#"<DA name="dataNs" fc="EX" bType="VisString255"/>"#, 0),
        (
            r#"<DA name="dataNs" fc="EX" bType="VisString255"><Val sGroup="1">One:2007A</Val><Val sGroup="2">Two:2007A</Val></DA>"#,
            1,
        ),
        (r#"<DA name="t" fc="ST" bType="Timestamp"/>"#, 3),
    ] {
        let model = declaration("", metadata)?;
        let path = object_path();
        let result = model.servers()[0].namespace_declarations(
            Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &path,
            },
            Limits::default(),
            &mut || Ok(()),
        )?;
        match (result.data.resolution, expected) {
            (Resolution::Unspecified, 0)
            | (Resolution::SettingGroupRequired, 1)
            | (Resolution::Absent, 3) => {}
            _ => return Err("namespace ambiguity was collapsed".into()),
        }
        assert!(matches!(result.cdc.resolution, Resolution::Absent));
    }
    assert!(declaration("", r#"<DA name="dataNs" fc="EX" bType="VisString255"><Val>One:2007A</Val><Val>Two:2007A</Val></DA>"#).is_err());
    Ok(())
}

#[test]
fn unread_mms_namespace_metadata_cannot_establish_declaration_absence() -> Result<(), Box<dyn Error>>
{
    let specification = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some(Cow::Borrowed("stVal")),
            specification: TypeSpecification::Boolean,
        }],
    };
    let fcd = Fcd {
        read: None,
        domain: "PlantDomain",
        logical_node: "GGIO1",
        object: "Ind",
        functional_constraint: FunctionalConstraint::St,
        specification: &specification,
    };
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            domains: &["PlantDomain"],
            fcds: &[fcd],
            data_sets: &[],
            reports: &[],
        },
        ObservationLimits::default(),
    )?;
    let path = object_path();
    let result = model.servers()[0].namespace_declarations(
        Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: &path,
        },
        Limits::default(),
        &mut || Ok(()),
    )?;
    for attribute in [&result.ld, &result.ln, &result.data, &result.cdc] {
        assert!(matches!(attribute.resolution, Resolution::Unobserved));
        assert!(attribute.declaration.is_none());
    }
    Ok(())
}

#[test]
fn metadata_shape_complete_work_and_final_cancellation_are_enforced() -> Result<(), Box<dyn Error>>
{
    let wrong = declaration(
        "",
        r#"<DA name="dataNs" fc="EX" bType="BOOLEAN"><Val>true</Val></DA>"#,
    )?;
    let path = object_path();
    assert!(matches!(
        wrong.servers()[0].namespace_declarations(
            Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &path
            },
            Limits::default(),
            &mut || Ok(())
        ),
        Err(ProtocolError::InvalidValue(_))
    ));
    let model = declaration("", METADATA)?;
    let mut calls = 0;
    model.servers()[0].namespace_declarations(
        Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: &path,
        },
        Limits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    let mut now = 0;
    assert!(matches!(
        model.servers()[0].namespace_declarations(
            Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &path
            },
            Limits::default(),
            &mut || {
                now += 1;
                if now == calls {
                    Err(ProtocolError::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(ProtocolError::Cancelled)
    ));
    assert!(matches!(
        model.servers()[0].namespace_declarations(
            Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &path
            },
            Limits {
                max_work: 1,
                ..Limits::default()
            },
            &mut || Ok(())
        ),
        Err(ProtocolError::LimitExceeded { .. })
    ));
    let mut invalid = object_path();
    invalid[0].indices.push(0);
    assert!(matches!(
        model.servers()[0].namespace_declarations(
            Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &invalid
            },
            Limits::default(),
            &mut || Ok(())
        ),
        Err(ProtocolError::InvalidValue(_))
    ));
    Ok(())
}

/// Complete-path lookup grows with index depth rather than the number of unrelated DAI records.
#[test]
fn concrete_namespace_lookup_uses_the_compiled_path_index() -> Result<(), Box<dyn Error>> {
    let mut work = Vec::new();
    for count in [10, 1000] {
        let instances = (0..count).map(|index| format!(r#"<SDI name="sub" ix="{index}"><DAI name="dataNs"><Val>Element:2020A</Val></DAI></SDI>"#)).collect::<String>();
        let xml = source(&instances, METADATA)?
            .replace(r#"<DOType id="SpsType" cdc="SPS">"#, &format!(r#"<DOType id="SpsType" cdc="SPS"><SDO name="sub" type="ChildType" count="{count}"/>"#))
            .replacen("<DAType", r#"<DOType id="ChildType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Default:2007B</Val></DA></DOType><DAType"#, 1);
        let model = compile_fixture(&xml, SclLimits::default())?;
        let path = [
            PathComponent {
                name: "Ind".into(),
                indices: Vec::new(),
            },
            PathComponent {
                name: "sub".into(),
                indices: vec![count - 1],
            },
        ];
        let result = model.servers()[0].namespace_declarations(
            Selection {
                domain: "PlantDomain",
                logical_node: "GGIO1",
                object: &path,
            },
            Limits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(result.data.origin, Some(Origin::Instance(_))));
        assert_eq!(result.data.values[0].lexical.as_ref(), "Element:2020A");
        work.push(result.work_used);
    }
    assert!(work[1] < work[0] * 4, "complete lookup work {work:?}");
    Ok(())
}

/// Namespace attribute names inside an ordinary constructed DA do not acquire a DO/SDO owner.
#[test]
fn coincidentally_named_bdas_do_not_become_namespace_scopes() -> Result<(), Box<dyn Error>> {
    let xml = source(r#"<SDI name="payload"><DAI name="dataNs"><Val>ordinary descriptive text</Val></DAI><DAI name="cdcNs"><Val>another private string</Val></DAI></SDI>"#, METADATA)?
        .replace(r#"<DOType id="SpsType" cdc="SPS">"#, r#"<DOType id="SpsType" cdc="SPS"><DA name="payload" fc="DC" bType="Struct" type="PayloadType"/>"#)
        .replacen("<DAType", r#"<DAType id="PayloadType"><BDA name="dataNs" bType="VisString255"/><BDA name="cdcNs" bType="VisString255"/></DAType><DAType"#, 1);
    let model = compile_fixture(&xml, SclLimits::default())?;
    let result = model.servers()[0].namespace_coverage(
        coverage::Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: "Ind",
        },
        &[],
        coverage::Limits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(result.entries().len(), 1);
    assert_eq!(result.root().data.values[0].lexical.as_ref(), "Data:2007B");
    Ok(())
}

/// A proven zero axis establishes an empty scope even when another extent is unknown.
#[test]
fn a_zero_axis_is_empty_under_an_unresolved_parent_extent() -> Result<(), Box<dyn Error>> {
    let xml = source("", METADATA)?
        .replace(r#"<DOType id="SpsType" cdc="SPS">"#, r#"<DOType id="SpsType" cdc="SPS"><SDO name="outer" type="OuterType" count="width"/><DA name="width" fc="CF" bType="INT32"/>"#)
        .replacen("<DAType", r#"<DOType id="OuterType" cdc="SPS"><SDO name="inner" type="InnerType" count="width"/><DA name="width" fc="CF" bType="INT32"><Val>0</Val></DA></DOType><DOType id="InnerType" cdc="SPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Default:2007B</Val></DA></DOType><DAType"#, 1);
    let model = compile_fixture(&xml, SclLimits::default())?;
    let result = model.servers()[0].namespace_coverage(
        coverage::Selection {
            domain: "PlantDomain",
            logical_node: "GGIO1",
            object: "Ind",
        },
        &[],
        coverage::Limits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(result.entries().len(), 3);
    assert!(matches!(
        result.entries()[1].position,
        coverage::Position::Template {
            remaining_instances: None
        }
    ));
    assert!(matches!(
        result.entries()[2].position,
        coverage::Position::Template {
            remaining_instances: Some(0)
        }
    ));
    Ok(())
}
