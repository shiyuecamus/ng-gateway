//! Verify that first-party fixtures and integration targets belong to the test tree.

use crate::architecture::workspace::Workspace;
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{fs, path::Path};

/// Check the exact target, dependency, and physical file rules of the first-party test layout.
pub(crate) fn inspect(metadata: &Workspace) -> AnyhowResult<usize> {
    let mut integration_targets = 0;
    for (directory, target) in metadata.test_targets() {
        let target = target
            .canonicalize()
            .with_context(|| format!("Cannot resolve test target {}", target.display()))?;
        ensure!(
            target.starts_with(&directory)
                && !target.starts_with(directory.join("support"))
                && !target.starts_with(directory.join("unit")),
            "Integration target {} must belong to its package test suite",
            target.display()
        );
        ensure!(
            target.file_name().is_some_and(|name| name != "common.rs"),
            "Shared test modules must be in a subdirectory: {}",
            target.display()
        );
        integration_targets += 1;
    }
    let consumers: Vec<_> = metadata.test_support_consumers().collect();
    ensure!(
        consumers.is_empty(),
        "Test support must use dev-dependencies: {consumers:?}"
    );
    for member in metadata.first_party() {
        let package = member.root();
        check_names(package, false)?;
        for directory in ["src", "tests", "benches", "examples"] {
            let directory = package.join(directory);
            if directory.is_dir() {
                check_names(&directory, true)?;
            }
        }
    }
    Ok(integration_targets)
}

/// Check package build entrypoints and Rust modules in the source and test trees.
fn check_names(directory: &Path, recursive: bool) -> AnyhowResult<()> {
    for entry in
        fs::read_dir(directory).with_context(|| format!("Cannot read {}", directory.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() && recursive {
            check_names(&path, true)?;
        } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "rs") {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("");
            ensure!(
                !redundant_name(stem),
                "Name {} for its scenario or responsibility.",
                path.display()
            );
        }
    }
    Ok(())
}

/// Find names that repeat the test category already expressed by the directory or module.
fn redundant_name(stem: &str) -> bool {
    matches!(
        stem.rsplit('_').next(),
        Some("support" | "test" | "tests" | "fixture" | "fixtures")
    )
}

#[cfg(test)]
mod tests {
    use super::redundant_name;

    /// Scenario and implementation names remain valid in both source trees.
    #[test]
    fn rust_files_describe_their_responsibility() {
        for stem in [
            "mod",
            "control_list",
            "owned_system",
            "embed_ui",
            "build_identity",
        ] {
            assert!(!redundant_name(stem), "{stem}");
        }
        for stem in [
            "fixture",
            "tests",
            "build_support",
            "config_test",
            "configuration_tests",
            "control_fixture",
            "source_fixtures",
        ] {
            assert!(redundant_name(stem), "{stem}");
        }
    }
}
