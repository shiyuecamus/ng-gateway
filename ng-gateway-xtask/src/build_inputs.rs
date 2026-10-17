//! Validate declared global inputs before Cargo can reuse a cached build script.

use crate::build_environment::EnvironmentNames;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{collections::BTreeSet, env, path::Path, process::Command};

/// Cargo's environment watcher can treat non-Unicode values as absent; native admission cannot.
pub(super) fn validate(root: &Path, arguments: &[String]) -> Result<()> {
    let mut command = Command::new("cargo");
    command.args(["metadata", "--format-version=1", "--locked"]);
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
        }
    }
    let output = command
        .current_dir(root)
        .output()
        .context("Failed to inspect native build input declarations")?;
    if !output.status.success() {
        bail!("Cannot inspect locked native build input declarations");
    }
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    validate_metadata(&metadata, &mut |name| match env::var(name) {
        Ok(_) | Err(env::VarError::NotPresent) => Ok(()),
        Err(env::VarError::NotUnicode(_)) => {
            bail!("Build environment input {name} is not Unicode")
        }
    })
}

/// Only workspace and local dependency declarations own global native inputs.
fn validate_metadata(metadata: &Value, read: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
    let mut names = BTreeSet::new();
    names.extend(EnvironmentNames::try_from(
        &metadata["metadata"]["ng-plugin-build"]["env"],
    )?);
    let packages = metadata["packages"]
        .as_array()
        .context("Cargo omitted packages")?;
    for package in packages {
        if package["source"].is_null() {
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

    /// An already cached SDK script cannot bypass exact local/global input admission.
    #[test]
    fn metadata_preflight_checks_local_inputs_and_preserves_error_without_values() -> Result<()> {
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
