//! Original input identity, namespace authority and lifetime regressions through real capture.
use ng_gateway_opcua_codegen::{batch::BatchLimits, prepare_generation};
use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
use opcua_codegen::{
    error::CodeGenErrorKind,
    ids::NodeIdCodeGenTarget,
    input::{
        context::{GenerationContext, InputLimits},
        snapshot::GenerationInputs,
        source::{SourceDeclaration, SourceDigest, SourceFormat},
    },
    CodeGenConfig, CodeGenTarget,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn context() -> Result<GenerationContext, Box<dyn std::error::Error>> {
    let root108 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root108
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let cancellation = Cancellation::scope(None, budget.clone())?;
    Ok(GenerationContext::new(
        budget,
        cancellation,
        Instant::now() + Duration::from_secs(60),
    )?)
}
fn limits() -> BatchLimits {
    BatchLimits {
        files: 8,
        total_bytes: 65536,
        file_bytes: 32768,
        artifact_bytes: 262144,
    }
}
fn source(
    root: &Path,
    id: &str,
    path: &str,
    format: SourceFormat,
) -> Result<SourceDeclaration, Box<dyn std::error::Error>> {
    Ok(SourceDeclaration {
        id: id.to_owned(),
        format,
        path: PathBuf::from(path),
        sha256: hex::encode(Sha256::digest(fs::read(root.join(path))?)).parse::<SourceDigest>()?,
    })
}
fn ids() -> CodeGenTarget {
    CodeGenTarget::Ids(NodeIdCodeGenTarget {
        source: "ids".to_owned(),
        output_file: "generated/ids.rs".into(),
        ..NodeIdCodeGenTarget::default()
    })
}
fn capture(
    root: &Path,
    config: &CodeGenConfig,
) -> Result<GenerationInputs, Box<dyn std::error::Error>> {
    let path = root.join("recipe.json");
    fs::write(&path, serde_json::to_vec(config)?)?;
    Ok(GenerationInputs::capture(
        &path,
        context()?,
        InputLimits::default(),
    )?)
}

const TYPE_OWNER_MODEL: &str = r#"<TypeDictionary
    xmlns="http://opcfoundation.org/BinarySchema/"
    xmlns:opc="http://opcfoundation.org/BinarySchema/"
    xmlns:ua="http://opcfoundation.org/UA/"
    TargetNamespace="urn:ng-gateway:type-owner-contract"
    DefaultByteOrder="LittleEndian">
  <EnumeratedType Name="Choice" LengthInBits="32">
    <EnumeratedValue Name="Off" Value="0"/>
    <EnumeratedValue Name="On" Value="1"/>
  </EnumeratedType>
  <StructuredType Name="Counter" BaseType="ua:ExtensionObject">
    <Field Name="Count" TypeName="opc:UInt32"/>
    <Field Name="Label" TypeName="opc:String"/>
  </StructuredType>
</TypeDictionary>"#;

#[test]
fn actual_type_producer_emits_self_foreign_and_renamed_owners_without_facades(
) -> Result<(), Box<dyn std::error::Error>> {
    for (types_path, macros_path) in [
        ("crate", "::opcua_macros"),
        ("::opcua_types", "::opcua_macros"),
        ("::ua_runtime", "::ua_macros"),
    ] {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("types.bsd"), TYPE_OWNER_MODEL)?;
        let config = CodeGenConfig {
            sources: vec![source(
                root.path(),
                "model",
                "types.bsd",
                SourceFormat::BinarySchema,
            )?],
            targets: vec![CodeGenTarget::Types(
                opcua_codegen::types::TypeCodeGenTarget {
                    source: "model".to_owned(),
                    output_dir: "generated".into(),
                    types_path: types_path.to_owned(),
                    macros_path: macros_path.to_owned(),
                    id_path: "crate::ids".to_owned(),
                    ..Default::default()
                },
            )],
            ..Default::default()
        };
        let batch = prepare_generation(capture(root.path(), &config)?, limits())?;
        let artifact = root.path().join("types.json");
        batch.publish_artifact(&artifact)?;
        let artifact: serde_json::Value = serde_json::from_slice(&fs::read(artifact)?)?;
        let contents = artifact["files"]
            .as_array()
            .ok_or("missing actual type artifacts")?
            .iter()
            .map(|file| file["content"].as_str().ok_or("missing type source"))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
        assert!(
            contents.contains(&format!("{macros_path}::ua_encodable")),
            "{contents}"
        );
        assert!(
            contents.contains(&format!("{macros_path}::AdmittedClone")),
            "{contents}"
        );
        assert!(
            contents.contains(&format!("types = {types_path}")),
            "{contents}"
        );
        assert!(contents.contains("self::counter::Counter"), "{contents}");
        // Canonical native module exports are distinct from facade or renamed relays.
        for file in artifact["files"]
            .as_array()
            .ok_or("missing actual type artifacts")?
        {
            let ast = syn::parse_file(file["content"].as_str().ok_or("missing actual source")?)?;
            let declared: std::collections::BTreeSet<_> = ast
                .items
                .iter()
                .filter_map(|item| {
                    if let syn::Item::Mod(module) = item {
                        Some(module.ident.to_string())
                    } else {
                        None
                    }
                })
                .collect();
            let mut exported = std::collections::BTreeSet::new();
            for item in &ast.items {
                let syn::Item::Use(import) = item else {
                    continue;
                };
                if !matches!(import.vis, syn::Visibility::Public(_)) {
                    continue;
                }
                let syn::UseTree::Path(path) = &import.tree else {
                    return Err("public producer relay is not a canonical module export".into());
                };
                assert!(import.leading_colon.is_none());
                assert!(matches!(path.tree.as_ref(), syn::UseTree::Glob(_)));
                assert!(declared.contains(&path.ident.to_string()));
                exported.insert(path.ident.to_string());
            }
            if file["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("/mod.rs"))
            {
                assert_eq!(
                    exported, declared,
                    "native flat API must export its real declared modules"
                );
            }
        }

        for obsolete in ["opcua::types", "mod opcua", "clone_box", "Box<dyn"] {
            assert!(
                !contents.contains(obsolete),
                "obsolete actual output {obsolete}: {contents}"
            );
        }
    }
    Ok(())
}

#[test]
fn invalid_type_owner_rejects_entire_batch_before_any_product_publication(
) -> Result<(), Box<dyn std::error::Error>> {
    for field in ["types_path", "macros_path", "id_path"] {
        for invalid in ["", "crate::", "Owner<u32>", "fn()"] {
            let root = tempfile::tempdir()?;
            fs::create_dir(root.path().join("generated"))?;
            let original = root.path().join("generated/ids.rs");
            fs::write(&original, "original admitted product")?;
            fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
            fs::write(root.path().join("types.bsd"), TYPE_OWNER_MODEL)?;
            let mut target = opcua_codegen::types::TypeCodeGenTarget {
                source: "model".to_owned(),
                output_dir: "generated/types".into(),
                ..Default::default()
            };
            match field {
                "types_path" => target.types_path = invalid.to_owned(),
                "macros_path" => target.macros_path = invalid.to_owned(),
                "id_path" => target.id_path = invalid.to_owned(),
                _ => unreachable!("the fixed owner field table is exhaustive"),
            }
            let config = CodeGenConfig {
                sources: vec![
                    source(root.path(), "ids", "nodes.csv", SourceFormat::NodeIds)?,
                    source(
                        root.path(),
                        "model",
                        "types.bsd",
                        SourceFormat::BinarySchema,
                    )?,
                ],
                targets: vec![ids(), CodeGenTarget::Types(target)],
                ..Default::default()
            };
            let failure = prepare_generation(capture(root.path(), &config)?, limits())
                .err()
                .ok_or("invalid owner published a generation")?;
            assert!(
                failure.to_string().contains("owner module path"),
                "{failure}"
            );
            assert_eq!(fs::read_to_string(original)?, "original admitted product");
            assert!(!root.path().join("generated/types").exists());
        }
    }
    Ok(())
}

#[test]
fn undeclared_csv_cannot_be_used_to_prepare_a_generation() -> Result<(), Box<dyn std::error::Error>>
{
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
    let config = CodeGenConfig {
        sources: Vec::new(),
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    let error = prepare_generation(capture(root.path(), &config)?, limits())
        .err()
        .ok_or("undeclared CSV bypassed admission")?;
    assert!(
        matches!(error.kind(),CodeGenErrorKind::InputContract(message) if message.contains("undeclared source ID")),
        "{error}"
    );
    assert!(!root.path().join("generated").exists());
    Ok(())
}

#[test]
fn duplicate_namespace_cannot_silently_replace_an_existing_source(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
    for name in ["first.xsd", "second.xsd"] {
        fs::write(
            root.path().join(name),
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:duplicate"/>"#,
        )?;
    }
    let mut config = CodeGenConfig {
        sources: vec![
            source(root.path(), "ids", "nodes.csv", SourceFormat::NodeIds)?,
            source(root.path(), "first", "first.xsd", SourceFormat::XmlSchema)?,
        ],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    assert!(prepare_generation(capture(root.path(), &config)?, limits()).is_ok());
    config.sources.push(source(
        root.path(),
        "second",
        "second.xsd",
        SourceFormat::XmlSchema,
    )?);
    let error = prepare_generation(capture(root.path(), &config)?, limits())
        .err()
        .ok_or("duplicate namespace silently overwrote authority")?;
    assert!(
        matches!(error.kind(),CodeGenErrorKind::InputContract(message) if message.contains("ambiguous XML-schema namespace")),
        "{error}"
    );
    // An explicit choice preserves legitimate multiple projections without insertion-order fallback.
    config
        .xml_schema_sources
        .insert("urn:duplicate".to_owned(), "first".to_owned());
    assert!(prepare_generation(capture(root.path(), &config)?, limits()).is_ok());
    config.sources.reverse();
    assert!(prepare_generation(capture(root.path(), &config)?, limits()).is_ok());
    Ok(())
}

#[test]
fn raw_leases_follow_original_snapshot_until_its_last_owner_and_quota_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let csv = "Example,123,Object\n";
    fs::write(root.path().join("nodes.csv"), csv)?;
    let config = CodeGenConfig {
        sources: vec![source(
            root.path(),
            "ids",
            "nodes.csv",
            SourceFormat::NodeIds,
        )?],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    let encoded = serde_json::to_vec(&config)?;
    let profile = root.path().join("recipe.json");
    fs::write(&profile, &encoded)?;
    // Measure only the canonical runtime scope allocation, rather than duplicating its private layout.
    let root109 = ByteBudget::control_bytes().expect("test root layout");
    let measure = ByteBudget::try_new(root109.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let scope = Cancellation::scope(None, measure.clone())?;
    let scope_bytes = measure.used_bytes();
    drop(scope);
    assert_eq!(measure.used_bytes(), root109);
    let raw_bytes = encoded.len() + csv.len();
    let budget = ByteBudget::try_new(scope_bytes + raw_bytes).expect("test budget admission");
    let cancellation = Cancellation::scope(None, budget.clone())?;
    let authority = GenerationContext::new(
        budget.clone(),
        cancellation.clone(),
        Instant::now() + Duration::from_secs(60),
    )?;
    let input = GenerationInputs::capture(&profile, authority.clone(), InputLimits::default())?;
    assert_eq!(budget.used_bytes(), scope_bytes + raw_bytes);
    let refusal = GenerationInputs::capture(&profile, authority.clone(), InputLimits::default())
        .err()
        .ok_or("second original snapshot exceeded raw aggregate quota")?;
    assert!(
        matches!(refusal.kind(), CodeGenErrorKind::Quota),
        "{refusal}"
    );
    assert_eq!(budget.used_bytes(), scope_bytes + raw_bytes);
    drop(input);
    assert_eq!(budget.used_bytes(), scope_bytes);
    let recovered = GenerationInputs::capture(&profile, authority.clone(), InputLimits::default())?;
    drop(authority);
    drop(cancellation);
    assert_eq!(budget.used_bytes(), scope_bytes + raw_bytes);
    drop(recovered);
    assert_eq!(budget.used_bytes(), root109);
    Ok(())
}

#[test]
fn wrong_expected_digest_cannot_retain_a_partial_raw_snapshot(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
    let mut declared = source(root.path(), "ids", "nodes.csv", SourceFormat::NodeIds)?;
    declared.sha256 = "00".repeat(32).parse()?;
    let config = CodeGenConfig {
        sources: vec![declared],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    let profile = root.path().join("recipe.json");
    fs::write(&profile, serde_json::to_vec(&config)?)?;
    let root110 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root110.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let cancellation = Cancellation::scope(None, budget.clone())?;
    let before = budget.used_bytes();
    let authority = GenerationContext::new(
        budget.clone(),
        cancellation,
        Instant::now() + Duration::from_secs(60),
    )?;
    let error = GenerationInputs::capture(&profile, authority, InputLimits::default())
        .err()
        .ok_or("wrong source digest was accepted")?;
    assert!(
        matches!(error.kind(), CodeGenErrorKind::DigestMismatch),
        "{error}"
    );
    assert!(budget.used_bytes() < before);
    assert_eq!(budget.used_bytes(), root110);
    Ok(())
}

#[test]
fn source_or_configuration_replacement_revokes_the_original_prepared_result(
) -> Result<(), Box<dyn std::error::Error>> {
    for replaced in ["nodes.csv", "recipe.json"] {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
        let config = CodeGenConfig {
            sources: vec![source(
                root.path(),
                "ids",
                "nodes.csv",
                SourceFormat::NodeIds,
            )?],
            targets: vec![ids()],
            ..CodeGenConfig::default()
        };
        let batch = prepare_generation(capture(root.path(), &config)?, limits())?;
        let bytes = fs::read(root.path().join(replaced))?;
        let replacement = root.path().join("replacement");
        fs::write(&replacement, &bytes)?;
        fs::rename(replacement, root.path().join(replaced))?;
        let artifact = root.path().join("generation.json");
        let error = batch
            .publish_artifact(&artifact)
            .err()
            .ok_or("replaced input incarnation published")?;
        assert!(
            matches!(error.kind(), CodeGenErrorKind::InputContract(_)),
            "{error}"
        );
        assert!(!artifact.exists());
        assert_eq!(fs::read(root.path().join(replaced))?, bytes);
    }
    Ok(())
}

#[test]
fn original_cancellation_blocks_capture_and_prepared_publication(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
    let config = CodeGenConfig {
        sources: vec![source(
            root.path(),
            "ids",
            "nodes.csv",
            SourceFormat::NodeIds,
        )?],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    let profile = root.path().join("recipe.json");
    fs::write(&profile, serde_json::to_vec(&config)?)?;
    let root111 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root111.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let cancellation = Cancellation::scope(None, budget.clone())?;
    let authority = GenerationContext::new(
        budget,
        cancellation.clone(),
        Instant::now() + Duration::from_secs(60),
    )?;
    let batch = prepare_generation(
        GenerationInputs::capture(&profile, authority.clone(), InputLimits::default())?,
        limits(),
    )?;
    cancellation.cancel();
    let artifact = root.path().join("generation.json");
    let error = batch
        .publish_artifact(&artifact)
        .err()
        .ok_or("cancelled original source published")?;
    assert!(matches!(error.kind(), CodeGenErrorKind::Cancelled));
    assert!(!artifact.exists());
    let error = GenerationInputs::capture(
        &root.path().join("missing-config.json"),
        authority,
        InputLimits::default(),
    )
    .err()
    .ok_or("cancelled capture started file work")?;
    assert!(
        matches!(error.kind(), CodeGenErrorKind::Cancelled),
        "{error}"
    );
    Ok(())
}

#[test]
fn prepared_result_does_not_extend_the_original_deadline() -> Result<(), Box<dyn std::error::Error>>
{
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
    let config = CodeGenConfig {
        sources: vec![source(
            root.path(),
            "ids",
            "nodes.csv",
            SourceFormat::NodeIds,
        )?],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    let profile = root.path().join("recipe.json");
    fs::write(&profile, serde_json::to_vec(&config)?)?;
    let root112 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root112.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let cancellation = Cancellation::scope(None, budget.clone())?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let authority = GenerationContext::new(budget, cancellation, deadline)?;
    let batch = prepare_generation(
        GenerationInputs::capture(&profile, authority, InputLimits::default())?,
        limits(),
    )?;
    std::thread::sleep(
        deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(5),
    );
    let artifact = root.path().join("generation.json");
    let error = batch
        .publish_artifact(&artifact)
        .err()
        .ok_or("prepared result extended its original deadline")?;
    assert!(matches!(error.kind(), CodeGenErrorKind::Deadline));
    assert!(!artifact.exists());
    Ok(())
}

#[test]
fn syntax_admission_precedes_recursive_xml_and_native_initial_reservations(
) -> Result<(), Box<dyn std::error::Error>> {
    let schema =
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:bounded"/>"#;
    let cases=[
        (format!("<!DOCTYPE xs:schema []>{schema}"),"DTD"),
        (format!("<xs:schema xmlns:xs=\"http://www.w3.org/2001/XMLSchema\" targetNamespace=\"urn:bounded\">{}{}</xs:schema>","<xs:annotation>".repeat(8),"</xs:annotation>".repeat(8)),"depth"),
        (format!("<!--{}-->{schema}","<".repeat(65)),"reservation"),
        (format!("<!--{}-->{schema}","=".repeat(65)),"reservation"),
        (r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:bounded" a="1" b="2" c="3"/>"#.to_owned(),"attributes"),
        (r#"<schema xmlns="urn:wrong" targetNamespace="urn:bounded"/>"#.to_owned(),"root name or namespace"),
    ];
    for (text, reason) in cases {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
        fs::write(root.path().join("schema.xsd"), text)?;
        let config = CodeGenConfig {
            sources: vec![
                source(root.path(), "ids", "nodes.csv", SourceFormat::NodeIds)?,
                source(root.path(), "schema", "schema.xsd", SourceFormat::XmlSchema)?,
            ],
            targets: vec![ids()],
            ..CodeGenConfig::default()
        };
        let profile = root.path().join("recipe.json");
        fs::write(&profile, serde_json::to_vec(&config)?)?;
        let input = GenerationInputs::capture(
            &profile,
            context()?,
            InputLimits {
                xml_depth: 4,
                xml_markers: 64,
                xml_attributes: 4,
                ..InputLimits::default()
            },
        )?;
        let error = prepare_generation(input, limits())
            .err()
            .ok_or("bounded XML source was accepted")?;
        assert!(
            matches!(error.kind(),CodeGenErrorKind::InputContract(message)|CodeGenErrorKind::InputLimit(message) if message.contains(reason)),
            "{reason}: {error}"
        );
        assert!(!root.path().join("generated").exists());
    }
    Ok(())
}

#[test]
fn declared_formats_accept_native_schema_roots_and_ignore_filename_extensions(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("ids.opaque"), "Example,123,Object\n")?;
    fs::write(
        root.path().join("types.opaque"),
        r#"<!--license--><xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:types"/>"#,
    )?;
    fs::write(
        root.path().join("binary.opaque"),
        r#"<TypeDictionary xmlns="http://opcfoundation.org/BinarySchema/" TargetNamespace="urn:binary" DefaultByteOrder="LittleEndian"/>"#,
    )?;
    fs::write(
        root.path().join("nodes.opaque"),
        r#"<!--license--><UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><Models><Model ModelUri="http://opcfoundation.org/UA/"/></Models></UANodeSet>"#,
    )?;
    let config = CodeGenConfig {
        sources: vec![
            source(root.path(), "ids", "ids.opaque", SourceFormat::NodeIds)?,
            source(
                root.path(),
                "types",
                "types.opaque",
                SourceFormat::XmlSchema,
            )?,
            source(
                root.path(),
                "binary",
                "binary.opaque",
                SourceFormat::BinarySchema,
            )?,
            source(root.path(), "ua", "nodes.opaque", SourceFormat::NodeSet)?,
        ],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    let batch = prepare_generation(capture(root.path(), &config)?, limits())?;
    let artifact = root.path().join("generation.json");
    batch.publish_artifact(&artifact)?;
    let value: serde_json::Value = serde_json::from_slice(&fs::read(artifact)?)?;
    assert_eq!(
        value["inputs"]["sources"]
            .as_array()
            .ok_or("missing source manifest")?
            .len(),
        4
    );
    Ok(())
}

#[test]
fn root_and_parent_directory_replacement_cannot_rebind_original_source_authority(
) -> Result<(), Box<dyn std::error::Error>> {
    for replace_root in [true, false] {
        let owner = tempfile::tempdir()?;
        let root = owner.path().join("root");
        fs::create_dir(&root)?;
        fs::create_dir(root.join("inner"))?;
        let csv = "Example,123,Object\n";
        fs::write(root.join("inner/nodes.csv"), csv)?;
        let config = CodeGenConfig {
            sources: vec![source(
                &root,
                "ids",
                "inner/nodes.csv",
                SourceFormat::NodeIds,
            )?],
            targets: vec![ids()],
            ..CodeGenConfig::default()
        };
        let batch = prepare_generation(capture(&root, &config)?, limits())?;
        if replace_root {
            let recipe = fs::read(root.join("recipe.json"))?;
            fs::rename(&root, owner.path().join("original-root"))?;
            fs::create_dir(&root)?;
            fs::create_dir(root.join("inner"))?;
            fs::write(root.join("inner/nodes.csv"), csv)?;
            fs::write(root.join("recipe.json"), recipe)?;
        } else {
            fs::rename(root.join("inner"), root.join("original-inner"))?;
            fs::create_dir(root.join("inner"))?;
            fs::write(root.join("inner/nodes.csv"), csv)?;
        }
        let artifact = root.join("generation.json");
        let error = batch
            .publish_artifact(&artifact)
            .err()
            .ok_or("original descriptor authority rebound to a replacement directory")?;
        assert!(
            matches!(error.kind(),CodeGenErrorKind::InputContract(message) if message.contains("incarnation")),
            "{error}"
        );
        assert!(!artifact.exists());
        assert_eq!(fs::read_to_string(root.join("inner/nodes.csv"))?, csv);
    }
    Ok(())
}

/// Real generation must reject malformed numeric tables before returning any prepared artifact.
fn assert_csv_rejected(csv: &str) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("nodes.csv"), csv)?;
    let config = CodeGenConfig {
        sources: vec![source(
            root.path(),
            "ids",
            "nodes.csv",
            SourceFormat::NodeIds,
        )?],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    assert!(
        prepare_generation(capture(root.path(), &config)?, limits()).is_err(),
        "invalid CSV was accepted: {csv:?}"
    );
    assert!(!root.path().join("generated").exists());
    Ok(())
}
#[test]
fn csv_rejects_empty_input() -> Result<(), Box<dyn std::error::Error>> {
    assert_csv_rejected("")
}
#[test]
fn csv_rejects_duplicate_numeric_identity() -> Result<(), Box<dyn std::error::Error>> {
    assert_csv_rejected("First,123,Object\nSecond,123,Variable\n")
}
#[test]
fn csv_rejects_duplicate_symbol_identity() -> Result<(), Box<dyn std::error::Error>> {
    assert_csv_rejected("First,123,Object\nFirst,124,Object\n")
}
#[test]
fn csv_rejects_signed_decimal_spelling() -> Result<(), Box<dyn std::error::Error>> {
    assert_csv_rejected("First,+123,Object\n")
}

#[test]
fn original_symbol_names_and_numeric_ids_survive_checked_rust_projection(
) -> Result<(), Box<dyn std::error::Error>> {
    let names = [
        "1", "__1", "a/b", "__a_b", "type", "self", "Self", "crate", "super", "r#type", "_",
        "東京", "é", "e\u{301}", "A,B", "A\"B",
    ];
    let mut csv = String::new();
    for (index, name) in names.iter().enumerate() {
        csv.push_str(&format!(
            "\"{}\",{},Object\n",
            name.replace('"', "\"\""),
            index + 1
        ));
    }
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("nodes.csv"), &csv)?;
    let config = CodeGenConfig {
        sources: vec![source(
            root.path(),
            "ids",
            "nodes.csv",
            SourceFormat::NodeIds,
        )?],
        targets: vec![ids()],
        ..CodeGenConfig::default()
    };
    let batch = prepare_generation(capture(root.path(), &config)?, limits())?;
    let artifact = root.path().join("generation.json");
    batch.publish_artifact(&artifact)?;
    let value: serde_json::Value = serde_json::from_slice(&fs::read(artifact)?)?;
    let generated_source = value["files"][0]["content"]
        .as_str()
        .ok_or("missing generated Rust")?;
    let parsed = syn::parse_file(generated_source)?;
    let enumeration = parsed
        .items
        .into_iter()
        .find_map(|item| {
            if let syn::Item::Enum(item) = item {
                Some(item)
            } else {
                None
            }
        })
        .ok_or("missing actual ID enum")?;
    let mut generated = std::collections::HashSet::new();
    for (index, variant) in enumeration.variants.iter().enumerate() {
        assert!(generated.insert(variant.ident.to_string()));
        let documentation = variant
            .attrs
            .iter()
            .find_map(|attribute| match &attribute.meta {
                syn::Meta::NameValue(value) if value.path.is_ident("doc") => match &value.value {
                    syn::Expr::Lit(value) => match &value.lit {
                        syn::Lit::Str(value) => Some(value.value()),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .ok_or("lost original SymbolName")?;
        assert_eq!(documentation, names[index]);
        let (_, expression) = variant
            .discriminant
            .as_ref()
            .ok_or("missing numeric identity")?;
        let syn::Expr::Lit(value) = expression else {
            return Err("wrong numeric identity AST".into());
        };
        let syn::Lit::Int(value) = &value.lit else {
            return Err("wrong numeric identity literal".into());
        };
        assert_eq!(value.base10_parse::<usize>()?, index + 1);
    }
    assert_eq!(generated.len(), names.len());
    Ok(())
}

/// Exercise XSD namespace-to-Rust routing; full NodeSet type-ID/QName validation remains N19-03.
fn argument_recipe(
    namespace: &str,
    root_path: &str,
    duplicate: bool,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let schema = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:ua="{namespace}" targetNamespace="{namespace}" elementFormDefault="qualified">
      <xs:complexType name="NodeId"><xs:sequence><xs:element name="Identifier" type="xs:string"/></xs:sequence></xs:complexType>
      <xs:complexType name="LocalizedText"><xs:sequence><xs:element name="Locale" type="xs:string"/><xs:element name="Text" type="xs:string"/></xs:sequence></xs:complexType>
      <xs:complexType name="ListOfUInt32"><xs:sequence><xs:element name="UInt32" type="xs:unsignedInt" minOccurs="0" maxOccurs="unbounded"/></xs:sequence></xs:complexType>
      <xs:complexType name="Argument"><xs:sequence><xs:element name="Name" type="xs:string"/><xs:element name="DataType" type="ua:NodeId"/><xs:element name="ValueRank" type="xs:int"/><xs:element name="ArrayDimensions" type="ua:ListOfUInt32" minOccurs="0"/><xs:element name="Description" type="ua:LocalizedText"/></xs:sequence></xs:complexType>
    </xs:schema>"#
    );
    fs::write(root.path().join("types.xsd"), schema)?;
    let nodes = format!(
        r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd" xmlns:ua="{namespace}"><Models><Model ModelUri="http://opcfoundation.org/UA/"/></Models>
      <UAVariable NodeId="i=50001" BrowseName="ArgumentContract" DataType="i=296" ValueRank="-1"><DisplayName>ArgumentContract</DisplayName><Value><ua:ExtensionObject><ua:TypeId><ua:Identifier>i=297</ua:Identifier></ua:TypeId><ua:Body><ua:Argument><ua:Name>Payload</ua:Name><ua:DataType><ua:Identifier>i=11</ua:Identifier></ua:DataType><ua:ValueRank>2</ua:ValueRank><ua:ArrayDimensions><ua:UInt32>0</ua:UInt32><ua:UInt32>3</ua:UInt32></ua:ArrayDimensions><ua:Description><ua:Locale>en</ua:Locale><ua:Text>Payload</ua:Text></ua:Description></ua:Argument></ua:Body></ua:ExtensionObject></Value></UAVariable>
    </UANodeSet>"#
    );
    fs::write(root.path().join("nodes.xml"), nodes)?;
    let mut types = vec![opcua_codegen::nodeset::XmlSchemaTypes {
        source: "types".into(),
        root_path: root_path.into(),
    }];
    if duplicate {
        types.push(opcua_codegen::nodeset::XmlSchemaTypes {
            source: "types".into(),
            root_path: "another::types".into(),
        });
    }
    let config = CodeGenConfig {
        sources: vec![
            source(root.path(), "types", "types.xsd", SourceFormat::XmlSchema)?,
            source(root.path(), "nodes", "nodes.xml", SourceFormat::NodeSet)?,
        ],
        targets: vec![CodeGenTarget::Nodes(
            opcua_codegen::nodeset::NodeSetCodeGenTarget {
                types_path: "opcua_types".into(),
                nodes_path: "opcua_nodes".into(),
                source: "nodes".into(),
                output_dir: "generated".into(),
                max_nodes_per_file: 8,
                types,
                name: "ArgumentContract".into(),
                extra_header: String::new(),
            },
        )],
        ..CodeGenConfig::default()
    };
    let batch = prepare_generation(capture(root.path(), &config)?, limits())?;
    let artifact = root.path().join("argument.json");
    batch.publish_artifact(&artifact)?;
    Ok(serde_json::from_slice(&fs::read(artifact)?)?)
}

#[test]
fn argument_producer_uses_core_identity_and_canonical_native_path(
) -> Result<(), Box<dyn std::error::Error>> {
    let artifact = argument_recipe(
        "http://opcfoundation.org/UA/2008/02/Types.xsd",
        "opcua_types",
        false,
    )?;
    let files = artifact["files"]
        .as_array()
        .ok_or("missing actual generated files")?;
    let contents = files
        .iter()
        .filter_map(|v| v["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        contents.contains("opcua_types::argument::Argument"),
        "{contents}"
    );
    #[derive(Default)]
    struct Dimensions {
        values: Vec<String>,
        reservation: Option<String>,
    }
    impl syn::visit_mut::VisitMut for Dimensions {
        fn visit_expr_method_call_mut(&mut self, expression: &mut syn::ExprMethodCall) {
            if expression.method == "push" {
                if let Some(syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Int(value),
                    ..
                })) = expression.args.first()
                {
                    self.values.push(value.base10_digits().to_owned());
                }
            } else if expression.method == "vector" {
                if let Some(syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Int(value),
                    ..
                })) = expression.args.first()
                {
                    self.reservation = Some(value.base10_digits().to_owned());
                }
            }
            syn::visit_mut::visit_expr_method_call_mut(self, expression);
        }
    }
    #[derive(Default)]
    struct Arguments {
        dimensions: Vec<Dimensions>,
    }
    impl syn::visit_mut::VisitMut for Arguments {
        fn visit_expr_struct_mut(&mut self, expression: &mut syn::ExprStruct) {
            if expression
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "Argument")
            {
                for field in &mut expression.fields {
                    if matches!(&field.member,syn::Member::Named(name) if name == "array_dimensions")
                    {
                        let mut dimensions = Dimensions::default();
                        syn::visit_mut::VisitMut::visit_expr_mut(&mut dimensions, &mut field.expr);
                        self.dimensions.push(dimensions);
                    }
                }
            }
            syn::visit_mut::visit_expr_struct_mut(self, expression);
        }
    }
    let mut arguments = Arguments::default();
    for file in files {
        let mut file = syn::parse_file(file["content"].as_str().ok_or("missing actual source")?)?;
        syn::visit_mut::VisitMut::visit_file_mut(&mut arguments, &mut file);
    }
    assert_eq!(arguments.dimensions.len(), 1);
    assert_eq!(arguments.dimensions[0].values, ["0", "3"]);
    assert_eq!(arguments.dimensions[0].reservation.as_deref(), Some("2"));
    assert!(!contents.contains("opcua_types::Argument {"));
    Ok(())
}

#[test]
fn argument_producer_keeps_a_custom_homonym_in_its_declared_module(
) -> Result<(), Box<dyn std::error::Error>> {
    let artifact = argument_recipe("urn:example:custom-argument", "example::custom", false)?;
    let files = artifact["files"]
        .as_array()
        .ok_or("missing actual generated files")?;
    let contents = files
        .iter()
        .filter_map(|v| v["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(contents.contains("example::custom::Argument"), "{contents}");
    assert!(!contents.contains("opcua_types::argument::Argument"));
    Ok(())
}

#[test]
fn argument_producer_rejects_an_ambiguous_catalog_before_output(
) -> Result<(), Box<dyn std::error::Error>> {
    let error = argument_recipe(
        "http://opcfoundation.org/UA/2008/02/Types.xsd",
        "opcua_types",
        true,
    )
    .err()
    .ok_or("duplicate XSD source silently replaced the previous type catalog")?;
    assert!(
        error.to_string().contains("duplicate XSD type declaration"),
        "{error}"
    );
    Ok(())
}

fn nodeset_binding_recipe(
    types_path: &str,
    nodes_path: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::write(
        root.path().join("nodes.xml"),
        r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd" xmlns:uax="http://opcfoundation.org/UA/2008/02/Types.xsd"><NamespaceUris><Uri>urn:ng-gateway:generated-nodeset</Uri></NamespaceUris><Models><Model ModelUri="urn:ng-gateway:generated-nodeset"/></Models>
      <UAObject NodeId="ns=1;i=1" BrowseName="1:Data"><DisplayName>literal opcua_types::UAString</DisplayName></UAObject>
      <UAObjectType NodeId="ns=1;i=2" BrowseName="1:ObjectType"><DisplayName>ObjectType</DisplayName></UAObjectType>
      <UAReferenceType NodeId="ns=1;i=3" BrowseName="1:ReferenceType"><DisplayName>ReferenceType</DisplayName><InverseName>Inverse</InverseName></UAReferenceType>
      <UADataType NodeId="ns=1;i=4" BrowseName="1:DataType" IsAbstract="true"><DisplayName>DataType</DisplayName></UADataType>
      <UAMethod NodeId="ns=1;i=5" BrowseName="1:Invoke" Executable="true" UserExecutable="true"><DisplayName>Invoke</DisplayName></UAMethod>
      <UAView NodeId="ns=1;i=6" BrowseName="1:View" EventNotifier="0"><DisplayName>View</DisplayName></UAView>
      <UAVariableType NodeId="ns=1;i=7" BrowseName="1:VariableType" DataType="i=7" ValueRank="-1"><DisplayName>VariableType</DisplayName><Value><uax:UInt32>7</uax:UInt32></Value></UAVariableType>
      <UAVariable NodeId="ns=1;s=sample" BrowseName="1:plain:child" DataType="i=7" ValueRank="-1"><DisplayName>Sample</DisplayName><Value><uax:UInt32>7</uax:UInt32></Value></UAVariable>
    </UANodeSet>"#,
    )?;
    let config = CodeGenConfig {
        sources: vec![source(
            root.path(),
            "nodes",
            "nodes.xml",
            SourceFormat::NodeSet,
        )?],
        targets: vec![CodeGenTarget::Nodes(
            opcua_codegen::nodeset::NodeSetCodeGenTarget {
                types_path: types_path.into(),
                nodes_path: nodes_path.into(),
                source: "nodes".into(),
                output_dir: "generated".into(),
                max_nodes_per_file: 8,
                types: Vec::new(),
                name: "GeneratedContract".into(),
                extra_header: String::new(),
            },
        )],
        ..CodeGenConfig::default()
    };
    let batch = prepare_generation(capture(root.path(), &config)?, limits())?;
    let artifact = root.path().join("generation.json");
    batch.publish_artifact(&artifact)?;
    Ok(serde_json::from_slice(&fs::read(artifact)?)?)
}

#[test]
fn nodeset_contract_generated_api_is_canonical_and_fallible(
) -> Result<(), Box<dyn std::error::Error>> {
    let artifact = nodeset_binding_recipe("opcua_types", "opcua_nodes")?;
    let files = artifact["files"]
        .as_array()
        .ok_or("missing generated files")?;
    let contents = files
        .iter()
        .filter_map(|v| v["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !contents.contains("opcua::"),
        "obsolete facade in actual output: {contents}"
    );
    assert!(
        contents.contains("opcua_types::namespaces::mapper::NodeSetNamespaceMapper"),
        "{contents}"
    );
    assert!(
        contents.contains("EncodingResult"),
        "node setup and construction errors are not propagated: {contents}"
    );
    assert!(!contents.contains("#[allow(unused)]"));
    Ok(())
}

#[test]
fn nodeset_contract_unregistered_bindings_are_typed_not_panicking(
) -> Result<(), Box<dyn std::error::Error>> {
    let artifact = nodeset_binding_recipe("opcua_types", "opcua_nodes")?;
    let files = artifact["files"]
        .as_array()
        .ok_or("missing generated files")?;
    let contents = files
        .iter()
        .filter_map(|v| v["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !contents.contains(".unwrap()"),
        "unregistered namespace is still a generated panic: {contents}"
    );
    assert!(
        contents.contains("BadNodeIdUnknown"),
        "missing typed namespace rejection: {contents}"
    );
    assert!(contents.contains("plain:child"));
    Ok(())
}

#[test]
fn actual_nodeset_owner_paths_preserve_literals_and_require_native_owners(
) -> Result<(), Box<dyn std::error::Error>> {
    for (types, nodes) in [
        ("crate", "::opcua_nodes"),
        ("::opcua_types", "crate"),
        ("::ua_runtime", "::ua_nodes"),
    ] {
        let artifact = nodeset_binding_recipe(types, nodes)?;
        let files = artifact["files"]
            .as_array()
            .ok_or("missing actual NodeSet outputs")?;
        let contents = files
            .iter()
            .map(|file| file["content"].as_str().ok_or("missing source"))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
        assert!(
            contents.contains(&format!(
                "{types}::namespaces::mapper::NodeSetNamespaceMapper"
            )),
            "{contents}"
        );
        assert!(
            contents.contains(&format!("{nodes}::import::NodeSetItems::new")),
            "{contents}"
        );
        assert!(contents.contains("literal opcua_types::UAString"));
        assert!(contents.contains("NodeSetNamespaces::from("), "{contents}");
        assert!(
            contents.contains("\"urn:ng-gateway:generated-nodeset\""),
            "{contents}"
        );
        for obsolete in [
            "Box<dyn",
            ".to_owned()",
            "get_own_namespaces",
            "from_message",
            "pub use",
        ] {
            assert!(
                !contents.contains(obsolete),
                "obsolete {obsolete}: {contents}"
            );
        }
    }
    for invalid in ["", "crate::", "Owner<u32>", "fn()"] {
        assert!(
            nodeset_binding_recipe(invalid, "opcua_nodes").is_err(),
            "{invalid}"
        );
        assert!(
            nodeset_binding_recipe("opcua_types", invalid).is_err(),
            "{invalid}"
        );
    }
    Ok(())
}

mod definition_contracts {
    use super::{capture, limits, source};
    use ng_gateway_opcua_codegen::prepare_generation;
    use opcua_codegen::{
        input::source::SourceFormat, nodeset::NodeSetCodeGenTarget, CodeGenConfig, CodeGenTarget,
    };
    use std::{error::Error, fs};
    use syn::{Expr, Item, ItemFn, Member};

    const BASE: &str = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>urn:definition-base</Uri></NamespaceUris><Models><Model ModelUri="urn:definition-base"/></Models>
      <UADataType NodeId="ns=1;i=20" BrowseName="1:Base" IsAbstract="true"><DisplayName>Base</DisplayName><References><Reference ReferenceType="i=45" IsForward="false">i=22</Reference></References><Definition Name="1:Base"><Field Name="A" DataType="ns=1;i=30"/></Definition></UADataType>
      <UADataType NodeId="ns=1;i=30" BrowseName="1:Leaf"><DisplayName>Leaf</DisplayName><References><Reference ReferenceType="i=45" IsForward="false">i=6</Reference></References></UADataType>
    </UANodeSet>"#;
    const CHILD: &str = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>urn:definition-child</Uri><Uri>urn:definition-base</Uri></NamespaceUris><Models><Model ModelUri="urn:definition-child"><RequiredModel ModelUri="urn:definition-base"/></Model></Models>
      <UADataType NodeId="ns=1;i=10" BrowseName="1:Choice"><DisplayName>Choice</DisplayName><References><Reference ReferenceType="i=45" IsForward="false">i=29</Reference></References><Definition Name="1:Choice"><Field Name="Unset" Value="-1"/><Field Name="Set" Value="1"/></Definition></UADataType>
      <UADataType NodeId="ns=1;i=21" BrowseName="1:Child"><DisplayName>Child</DisplayName><References><Reference ReferenceType="i=45" IsForward="false">ns=2;i=20</Reference></References><Definition Name="1:Child"><Field Name="B" DataType="i=12" ValueRank="1"/></Definition></UADataType>
    </UANodeSet>"#;

    fn generate(child: &str) -> Result<serde_json::Value, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("base.xml"), BASE)?;
        fs::write(root.path().join("child.xml"), child)?;
        let config = CodeGenConfig {
            sources: vec![
                source(root.path(), "base", "base.xml", SourceFormat::NodeSet)?,
                source(root.path(), "child", "child.xml", SourceFormat::NodeSet)?,
            ],
            targets: vec![CodeGenTarget::Nodes(NodeSetCodeGenTarget {
                source: "child".into(),
                types_path: "opcua_types".into(),
                nodes_path: "opcua_nodes".into(),
                output_dir: "generated".into(),
                max_nodes_per_file: 8,
                types: Vec::new(),
                name: "Definitions".into(),
                extra_header: String::new(),
            })],
            ..Default::default()
        };
        let batch = prepare_generation(capture(root.path(), &config)?, limits())?;
        let artifact = root.path().join("artifact.json");
        batch.publish_artifact(&artifact)?;
        Ok(serde_json::from_slice(&fs::read(artifact)?)?)
    }
    fn function(artifact: &serde_json::Value, name: &str) -> Result<ItemFn, Box<dyn Error>> {
        for file in artifact["files"].as_array().ok_or("missing files")? {
            for item in syn::parse_file(file["content"].as_str().ok_or("missing source")?)?.items {
                if let Item::Fn(item) = item {
                    if item.sig.ident == name {
                        return Ok(item);
                    }
                }
            }
        }
        Err("missing generated function".into())
    }
    fn structures(item: &mut ItemFn, name: &str) -> Vec<syn::ExprStruct> {
        struct Find<'a> {
            name: &'a str,
            values: Vec<syn::ExprStruct>,
        }
        impl syn::visit_mut::VisitMut for Find<'_> {
            fn visit_expr_struct_mut(&mut self, value: &mut syn::ExprStruct) {
                if value
                    .path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == self.name)
                {
                    self.values.push(value.clone());
                }
                syn::visit_mut::visit_expr_struct_mut(self, value);
            }
        }
        let mut find = Find {
            name,
            values: Vec::new(),
        };
        syn::visit_mut::VisitMut::visit_item_fn_mut(&mut find, item);
        find.values
    }
    fn field<'a>(value: &'a syn::ExprStruct, name: &str) -> Result<&'a Expr, Box<dyn Error>> {
        value
            .fields
            .iter()
            .find(|field| matches!(&field.member,Member::Named(member)if member==name))
            .map(|field| &field.expr)
            .ok_or_else(|| "missing actual generated field".into())
    }
    fn string_literal(value: &Expr) -> Result<String, Box<dyn Error>> {
        struct Strings(Vec<String>);
        impl syn::visit_mut::VisitMut for Strings {
            fn visit_lit_str_mut(&mut self, value: &mut syn::LitStr) {
                self.0.push(value.value());
            }
        }
        let mut strings = Strings(Vec::new());
        let mut value = value.clone();
        syn::visit_mut::VisitMut::visit_expr_mut(&mut strings, &mut value);
        strings
            .0
            .into_iter()
            .next()
            .ok_or_else(|| "missing actual literal".into())
    }
    fn numeric_id(value: &Expr) -> Result<u32, Box<dyn Error>> {
        let Expr::Call(call) = value else {
            return Err("not a NodeId constructor".into());
        };
        let Some(Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(value),
            ..
        })) = call.args.iter().nth(1)
        else {
            return Err("not a numeric NodeId".into());
        };
        Ok(value.base10_parse()?)
    }
    #[test]
    fn negative_enum_and_cross_document_inheritance_keep_exact_parent_fields(
    ) -> Result<(), Box<dyn Error>> {
        let artifact = generate(CHILD)?;
        let mut enumeration = function(&artifact, "make_data_type_0")?;
        assert_eq!(structures(&mut enumeration, "EnumDefinition").len(), 1);
        assert!(structures(&mut enumeration, "StructureDefinition").is_empty());
        let enums = structures(&mut enumeration, "EnumField");
        assert_eq!(enums.len(), 2);
        assert_eq!(string_literal(field(&enums[0], "name")?)?, "Unset");
        let Expr::Unary(negative) = field(&enums[0], "value")? else {
            return Err("negative enum value lost".into());
        };
        assert!(matches!(negative.op, syn::UnOp::Neg(_)));
        let Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(value),
            ..
        }) = negative.expr.as_ref()
        else {
            return Err("negative enum magnitude lost".into());
        };
        assert_eq!(value.base10_parse::<i64>()?, 1);
        let mut child = function(&artifact, "make_data_type_1")?;
        let defs = structures(&mut child, "StructureDefinition");
        assert_eq!(defs.len(), 1);
        assert_eq!(numeric_id(field(&defs[0], "base_data_type")?)?, 20);
        assert_eq!(
            string_literal(field(&defs[0], "base_data_type")?)?,
            "urn:definition-base"
        );
        let fields = structures(&mut child, "StructureField");
        assert_eq!(fields.len(), 2);
        assert_eq!(string_literal(field(&fields[0], "name")?)?, "A");
        assert_eq!(numeric_id(field(&fields[0], "data_type")?)?, 30);
        assert_eq!(
            string_literal(field(&fields[0], "data_type")?)?,
            "urn:definition-base"
        );
        assert_eq!(string_literal(field(&fields[1], "name")?)?, "B");
        assert!(matches!(
            field(&fields[1], "array_dimensions")?,
            Expr::Call(_)
        ));
        Ok(())
    }
    #[test]
    fn invalid_definition_cycles_duplicate_fields_and_flag_combinations_reject_entire_batch(
    ) -> Result<(), Box<dyn Error>> {
        for malformed in [
            CHILD.replace(">ns=2;i=20</Reference>", ">ns=1;i=21</Reference>"),
            CHILD.replace("Name=\"B\"", "Name=\"A\""),
            CHILD.replace(
                "Name=\"B\"",
                "Name=\"B\" IsOptional=\"true\" AllowSubTypes=\"true\"",
            ),
            CHILD
                .replace("Name=\"1:Child\"", "Name=\"1:Child\" IsUnion=\"true\"")
                .replace("Name=\"B\"", "Name=\"B\" IsOptional=\"true\""),
        ] {
            assert!(generate(&malformed).is_err(), "{malformed}");
        }
        Ok(())
    }
    #[test]
    fn allow_subtypes_maps_native_structure_type_without_conflating_optional_fields(
    ) -> Result<(), Box<dyn Error>> {
        let input = CHILD.replace(
            "Name=\"B\" DataType=\"i=12\"",
            "Name=\"B\" DataType=\"ns=2;i=20\" AllowSubTypes=\"true\"",
        );
        let artifact = generate(&input)?;
        let mut child = function(&artifact, "make_data_type_1")?;
        let defs = structures(&mut child, "StructureDefinition");
        let Expr::Path(kind) = field(&defs[0], "structure_type")? else {
            return Err("missing native structure type".into());
        };
        assert!(kind
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "StructureWithSubtypedValues"));
        let fields = structures(&mut child, "StructureField");
        assert!(
            matches!(field(&fields[1],"is_optional")?,Expr::Lit(syn::ExprLit{lit:syn::Lit::Bool(value),..})if value.value)
        );
        Ok(())
    }
}
