//! Validate declared global inputs before Cargo can reuse a cached build script.

use crate::{build_environment::EnvironmentNames, verify::evidence::decode};
use anyhow::{bail, Context, Result as AnyhowResult};
use env::VarError;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Component, Path, PathBuf},
    process::Command,
};

/// Actual Cargo output root and package identities for one coherent build.
pub(super) struct BuildInputs {
    /// Host directory selected by Cargo configuration, environment and CLI precedence.
    pub(super) target_directory: PathBuf,
    /// Package names mapped to the exact identities emitted in Cargo build events.
    pub(super) package_ids: BTreeMap<String, String>,
}

/// Cargo emits an explicit null source for local packages.
fn local(package: &Value) -> AnyhowResult<bool> {
    match package.get("source") {
        Some(Value::Null) => Ok(true),
        Some(Value::String(source)) if !source.is_empty() => Ok(false),
        _ => bail!("Missing or invalid Cargo package source"),
    }
}

impl BuildInputs {
    /// Validate declared inputs before Cargo can reuse a cached build script.
    pub(super) fn inspect(root: &Path, arguments: &[String]) -> AnyhowResult<Self> {
        let mut command = Command::new("cargo");
        command.args(["metadata", "--format-version=1", "--locked"]);
        let mut target_directory = None;
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            if matches!(argument.as_str(), "--features" | "-F" | "--config") {
                let value = arguments
                    .next()
                    .context("Missing Cargo metadata option value")?;
                command.args([
                    if argument == "-F" {
                        "--features"
                    } else {
                        argument
                    },
                    value,
                ]);
            } else if argument.starts_with("--features=")
                || argument.starts_with("--config=")
                || matches!(
                    argument.as_str(),
                    "--all-features" | "--no-default-features" | "--offline" | "--frozen"
                )
            {
                command.arg(argument);
            } else if argument == "--target" {
                let target = arguments.next().context("Missing Cargo target value")?;
                command.args(["--filter-platform", target]);
            } else if let Some(target) = argument.strip_prefix("--target=") {
                command.args(["--filter-platform", target]);
            } else if argument == "--target-dir" {
                target_directory = Some(PathBuf::from(
                    arguments.next().context("Missing Cargo target directory")?,
                ));
            } else if let Some(directory) = argument.strip_prefix("--target-dir=") {
                if directory.is_empty() {
                    bail!("Missing Cargo target directory");
                }
                target_directory = Some(PathBuf::from(directory));
            }
        }
        let output = command
            .current_dir(root)
            .output()
            .context("Failed to inspect native build input declarations")?;
        if !output.status.success() {
            bail!("Cannot inspect locked native build input declarations");
        }
        let metadata: Value = decode(output.stdout.as_slice())?;
        validate_metadata(&metadata, &mut |name| match env::var(name) {
            Ok(_) | Err(VarError::NotPresent) => Ok(()),
            Err(VarError::NotUnicode(_)) => {
                bail!("Build environment input {name} is not Unicode")
            }
        })?;
        Self::from_metadata(root, &metadata, target_directory)
    }

    /// Keep explicit build output arguments ahead of metadata's environment/config default.
    fn from_metadata(root: &Path, metadata: &Value, target: Option<PathBuf>) -> AnyhowResult<Self> {
        let directory = match target {
            Some(directory) => directory,
            None => PathBuf::from(
                metadata["target_directory"]
                    .as_str()
                    .context("Cargo omitted its target directory")?,
            ),
        };
        let target_directory = if directory.is_absolute() {
            directory
        } else {
            root.join(directory)
        };
        let mut package_ids = BTreeMap::new();
        for package in metadata["packages"]
            .as_array()
            .context("Cargo omitted packages")?
        {
            let name = package["name"]
                .as_str()
                .context("Cargo omitted package name")?;
            let id = package["id"]
                .as_str()
                .context("Cargo omitted package identity")?;
            // Workspace package names are unambiguous even when dependencies have multiple versions.
            if local(package)? && package_ids.insert(name.to_owned(), id.to_owned()).is_some() {
                bail!("Ambiguous local build package {name}");
            }
        }
        Ok(Self {
            target_directory,
            package_ids,
        })
    }

    /// Resolve only this invocation's host paths or the fixed Cross target mount.
    pub(super) fn resolve_artifact(&self, reported: &Path, cross: bool) -> AnyhowResult<PathBuf> {
        if !reported.is_absolute()
            || reported
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            bail!(
                "Cargo reported an invalid artifact path: {}",
                reported.display()
            );
        }
        let host = if reported.starts_with(&self.target_directory) {
            reported.to_path_buf()
        } else if cross && reported.starts_with("/target") {
            self.target_directory
                .join(reported.strip_prefix("/target").with_context(|| {
                    format!(
                        "Cross artifact is outside its target mount: {}",
                        reported.display()
                    )
                })?)
        } else {
            reported.to_path_buf()
        };
        let root = self
            .target_directory
            .canonicalize()
            .context("Cannot resolve the selected Cargo target directory")?;
        if !host
            .symlink_metadata()
            .with_context(|| format!("Cannot inspect reported Cargo artifact {}", host.display()))?
            .is_file()
        {
            bail!(
                "Reported Cargo artifact is not a regular file: {}",
                host.display()
            );
        }
        let resolved = host.canonicalize().with_context(|| {
            format!("Cannot resolve reported Cargo artifact {}", host.display())
        })?;
        if !resolved.starts_with(root) || !resolved.is_file() {
            bail!(
                "Cargo artifact escapes its target directory: {}",
                host.display()
            );
        }
        Ok(resolved)
    }
}

/// Only workspace and local dependency declarations own global native inputs.
fn validate_metadata(
    metadata: &Value,
    read: &mut dyn FnMut(&str) -> AnyhowResult<()>,
) -> AnyhowResult<()> {
    let mut names = BTreeSet::new();
    names.extend(EnvironmentNames::try_from(
        &metadata["metadata"]["ng-plugin-build"]["env"],
    )?);
    let packages = metadata["packages"]
        .as_array()
        .context("Cargo omitted packages")?;
    for package in packages {
        if local(package)? {
            if let Some(declaration) = package["metadata"].get("ng-plugin-build") {
                names.extend(EnvironmentNames::try_from(&declaration["env"])?);
            }
        }
    }
    for name in names {
        read(name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    use super::*;
    use anyhow::Result as AnyhowResult;

    /// Explicit build CLI output roots override Cargo's resolved environment/config default.
    #[test]
    fn metadata_output_root_and_explicit_target_directory_keep_cargo_precedence() -> AnyhowResult<()>
    {
        let metadata = serde_json::json!({"target_directory":"/configured/output",
            "packages":[{"name":"ng-gateway-bin","id":"host-id","source":null},
            {"name":"registry-only","id":"registry-id","source":"registry"}]});
        let root = Path::new("/workspace");
        let configured = BuildInputs::from_metadata(root, &metadata, None)?;
        assert_eq!(configured.target_directory, Path::new("/configured/output"));
        assert_eq!(
            configured.package_ids,
            BTreeMap::from([("ng-gateway-bin".to_owned(), "host-id".to_owned())])
        );
        for (requested, expected) in [
            ("relative-output", "/workspace/relative-output"),
            ("/explicit/output", "/explicit/output"),
        ] {
            let explicit =
                BuildInputs::from_metadata(root, &metadata, Some(PathBuf::from(requested)))?;
            assert_eq!(explicit.target_directory, Path::new(expected));
        }
        Ok(())
    }

    /// An already cached SDK script cannot bypass exact local/global input admission.
    #[test]
    fn metadata_preflight_checks_local_inputs_and_preserves_error_without_values(
    ) -> AnyhowResult<()> {
        let metadata = serde_json::json!({"metadata":{"ng-plugin-build":{"env":["CC"]}},
            "packages":[{"source":null,"metadata":{"ng-plugin-build":{"inputs":[],"env":["CUSTOM_NATIVE_FLAGS","CC"]}}},
            {"source":"registry","metadata":{"ng-plugin-build":{"env":["IGNORED_REGISTRY_SETTING"]}}}]});
        let mut read = Vec::new();
        validate_metadata(&metadata, &mut |name| {
            read.push(name.to_owned());
            Ok(())
        })?;
        assert_eq!(read, ["CC", "CUSTOM_NATIVE_FLAGS"]);
        let error = validate_metadata(&metadata, &mut |name| {
            if name == "CUSTOM_NATIVE_FLAGS" {
                bail!("Build environment input {name} is not Unicode");
            }
            Ok(())
        })
        .expect_err("invalid native input must be refused before cached Cargo reuse");
        assert_eq!(
            error.to_string(),
            "Build environment input CUSTOM_NATIVE_FLAGS is not Unicode"
        );
        for env in [
            Value::Null,
            serde_json::json!(["CC", "CC"]),
            serde_json::json!(["BAD\nNAME"]),
            serde_json::json!(["CARGO_CFG_TARGET"]),
            serde_json::json!(["OUT_DIR"]),
        ] {
            let bad = serde_json::json!({"metadata":{"ng-plugin-build":{"env":env}},"packages":[]});
            let mut called = false;
            assert!(validate_metadata(&bad, &mut |_| {
                called = true;
                Ok(())
            })
            .is_err());
            assert!(!called);
        }
        Ok(())
    }
}
