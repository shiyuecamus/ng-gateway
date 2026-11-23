#![warn(missing_docs)]
//! Bounded OPC UA generation artifacts owned by the engineering entrypoint.

/// Complete output bounds and atomic artifact publication.
pub mod batch;

use batch::{BatchLimits, PreparedGeneration};
use opcua_codegen::{
    error::CodeGenError, input::snapshot::GenerationInputs, render_generation, CodeGenConfig,
    CodeGenTarget,
};

fn validate_header(header: &str) -> Result<(), CodeGenError> {
    let syntax = syn::parse_file(header)?;
    if !syntax.attrs.is_empty()
        || !syntax.items.is_empty()
        || syntax.shebang.is_some()
        || syntax.frontmatter.is_some()
    {
        return Err(CodeGenError::other("generation headers may contain comments only; Rust facade or relay definitions are forbidden"));
    }
    Ok(())
}

/// Prepare one complete artifact from the original captured inputs.
/// Product source application remains a separate reviewed operation.
pub fn prepare_generation(
    inputs: GenerationInputs,
    limits: BatchLimits,
) -> Result<PreparedGeneration, CodeGenError> {
    inputs.check_current()?;
    let configuration: &CodeGenConfig = inputs.as_ref();
    validate_header(&configuration.extra_header)?;
    for target in &configuration.targets {
        let header = match target {
            CodeGenTarget::Types(target) => &target.extra_header,
            CodeGenTarget::Nodes(target) => &target.extra_header,
            CodeGenTarget::Ids(target) => &target.extra_header,
            CodeGenTarget::Events(target) => &target.extra_header,
        };
        validate_header(header)?;
    }
    let mut batch = PreparedGeneration::new(limits)?;
    render_generation(&inputs, |path, header, source| match header {
        Some(header) => batch.add_file(path, header, source),
        None => batch.append_file(path, source),
    })?;
    batch.bind_inputs(inputs)?;
    batch.seal()?;
    Ok(batch)
}

#[cfg(test)]
#[path = "../tests/unit/generation_inputs.rs"]
mod test_support;

#[cfg(test)]
mod generation_tests {
    use crate::{batch::BatchLimits, prepare_generation, test_support};
    use opcua_codegen::{ids::NodeIdCodeGenTarget, CodeGenConfig, CodeGenTarget};
    use sha2::Digest;
    use std::fs;
    fn limits() -> BatchLimits {
        BatchLimits {
            files: 8,
            total_bytes: 65536,
            file_bytes: 32768,
            artifact_bytes: 262144,
        }
    }
    fn ids(source: &str, output: &str) -> CodeGenTarget {
        CodeGenTarget::Ids(NodeIdCodeGenTarget {
            source: source.to_owned(),
            output_file: output.into(),
            type_name: None,
            extra_header: String::new(),
            ..NodeIdCodeGenTarget::default()
        })
    }

    #[test]
    fn later_target_input_failure_cannot_delete_or_modify_existing_product(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("generated"))?;
        let sentinel = root.path().join("generated/node_ids.rs");
        fs::write(&sentinel, "original C2 source")?;
        fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
        let config = CodeGenConfig {
            sources: vec![test_support::node_ids(root.path())?],
            targets: vec![
                ids("ids", "generated/node_ids.rs"),
                ids("missing", "generated/later.rs"),
            ],
            ..CodeGenConfig::default()
        };
        let inputs = test_support::capture(root.path(), &config)?;
        let error = prepare_generation(inputs, limits())
            .err()
            .ok_or("expected undeclared later input rejection")?;
        assert!(
            matches!(error.kind(),opcua_codegen::error::CodeGenErrorKind::InputContract(message) if message.contains("undeclared source ID")),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&sentinel)?, "original C2 source");
        assert!(!root.path().join("generated/later.rs").exists());
        assert_eq!(fs::read_dir(root.path().join("generated"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn raw_rust_header_cannot_reintroduce_facade_or_reexport(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("nodes.csv"), "Example,123,Object\n")?;
        let config = |header: &str| -> Result<CodeGenConfig, Box<dyn std::error::Error>> {
            Ok(CodeGenConfig {
                extra_header: header.to_owned(),
                sources: vec![test_support::node_ids(root.path())?],
                targets: vec![ids("ids", "generated/node_ids.rs")],
                ..CodeGenConfig::default()
            })
        };
        let good = config("// reviewed license header\n")?;
        assert!(prepare_generation(test_support::capture(root.path(), &good)?, limits()).is_ok());
        for header in [
            "#[allow(unused)] mod opcua { pub use opcua_types as types; }",
            "use opcua_types as types;",
            "#![allow(unused)]",
        ] {
            let error = prepare_generation(
                test_support::capture(root.path(), &config(header)?)?,
                limits(),
            )
            .err()
            .ok_or("expected header policy rejection")?;
            assert!(
                matches!(error.kind(),opcua_codegen::error::CodeGenErrorKind::Other(message) if message.contains("headers may contain comments only")),
                "{error}"
            );
            assert!(!root.path().join("generated").exists());
        }
        Ok(())
    }

    #[test]
    fn actual_ids_generation_produces_artifact_without_applying_product(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let csv = "Example,123,Object\n";
        fs::write(root.path().join("nodes.csv"), csv)?;
        let config = CodeGenConfig {
            sources: vec![test_support::node_ids(root.path())?],
            targets: vec![ids("ids", "generated/node_ids.rs")],
            ..CodeGenConfig::default()
        };
        let inputs = test_support::capture(root.path(), &config)?;
        let batch = prepare_generation(inputs, limits())?;
        assert!(!root.path().join("generated").exists());
        let artifact = root.path().join("generation.json");
        batch.publish_artifact(&artifact)?;
        let value: serde_json::Value = serde_json::from_slice(&fs::read(artifact)?)?;
        assert_eq!(value["format_version"], 2);
        assert_eq!(value["files"][0]["path"], "generated/node_ids.rs");
        assert!(value["files"][0]["content"]
            .as_str()
            .is_some_and(|s| s.contains("Example = 123")));
        assert_eq!(value["inputs"]["sources"][0]["source_id"], "ids");
        assert_eq!(
            value["inputs"]["sources"][0]["sha256"],
            hex::encode(sha2::Sha256::digest(csv.as_bytes()))
        );
        assert_eq!(
            value["inputs"]["configuration"]["sha256"],
            hex::encode(sha2::Sha256::digest(fs::read(
                root.path().join("recipe.json")
            )?))
        );
        assert!(!root.path().join("generated").exists());
        Ok(())
    }
}
