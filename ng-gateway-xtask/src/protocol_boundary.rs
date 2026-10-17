//! Check the declared boundary of audited protocol libraries using Cargo's resolved metadata.

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use syn::{visit::Visit, ItemMod, ItemUse, Visibility};

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
    features: Vec<String>,
    uses_default_features: bool,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    crate_types: Vec<String>,
}

pub(super) fn check(root: &Path) -> Result<()> {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--format-version=1",
            "--no-deps",
            "--all-features",
        ])
        .current_dir(root)
        .output()
        .context("Failed to inspect protocol package boundaries")?;
    ensure!(
        output.status.success(),
        "Cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Metadata = serde_json::from_slice(&output.stdout)?;
    let protocol_root = root.join("ng-gateway-protocols");
    let kernel_names: HashSet<_> = metadata
        .packages
        .iter()
        .filter(|package| package.manifest_path.starts_with(&protocol_root))
        .map(|package| package.name.as_str())
        .collect();
    let mut count = 0;
    for package in metadata
        .packages
        .iter()
        .filter(|package| package.manifest_path.starts_with(&protocol_root))
    {
        count += 1;
        ensure!(
            package.name.starts_with("ng-proto-"),
            "Protocol package {} must identify its protocol boundary",
            package.name
        );
        // This is an explicit review gate, not a blacklist that a renamed runtime
        // dependency can bypass. Extend only alongside a reviewed kernel requirement.
        for dependency in package
            .dependencies
            .iter()
            .filter(|dependency| dependency.kind.as_deref() != Some("dev"))
        {
            ensure!(
                dependency.kind.is_none(),
                "Protocol package {} must not execute a build script dependency {}",
                package.name,
                dependency.name
            );
            let reviewed_xml = package.name == "ng-proto-iec61850"
                && dependency.name == "quick-xml"
                && dependency.features.is_empty()
                && !dependency.uses_default_features;
            // S7 calendar formats require deterministic date arithmetic only.
            // Explicit std without defaults excludes chrono's system clock and IANA/runtime features.
            let reviewed_calendar = package.name == "ng-proto-s7"
                && dependency.name == "chrono"
                && dependency.features == ["std"]
                && !dependency.uses_default_features;
            ensure!(matches!(dependency.name.as_str(), "bytes" | "thiserror") || reviewed_xml || reviewed_calendar,
                "Protocol package {} depends on unreviewed production infrastructure {} (SDK, runtime, transport and IEC implementation dependencies belong outside the kernel)", package.name, dependency.name);
        }
        ensure!(
            package.targets.iter().all(|target| target
                .kind
                .iter()
                .all(|kind| matches!(kind.as_str(), "lib" | "test" | "bench" | "example"))
                && target
                    .crate_types
                    .iter()
                    .all(|kind| matches!(kind.as_str(), "lib" | "rlib" | "bin"))),
            "Protocol package {} cannot be a driver cdylib, executable or custom build target",
            package.name
        );
        println!("Protocol boundary verified: {}", package.name);
        inspect_module_boundary(package, false)?;
    }
    let southward_root = root.join("ng-gateway-southward");
    for package in metadata.packages.iter().filter(|package| {
        package.manifest_path.starts_with(&southward_root)
            && package.dependencies.iter().any(|dependency| {
                dependency.kind.is_none() && kernel_names.contains(dependency.name.as_str())
            })
    }) {
        inspect_module_boundary(package, true)?;
        println!(
            "Extracted driver module ownership verified: {}",
            package.name
        );
    }
    let engineering_root = root.join("ng-gateway-engineering");
    for package in metadata
        .packages
        .iter()
        .filter(|package| package.manifest_path.starts_with(&engineering_root))
    {
        ensure!(
            package.name.starts_with("ng-engineering-"),
            "Engineering package {} must identify its adapter boundary",
            package.name
        );
        for dependency in package
            .dependencies
            .iter()
            .filter(|dependency| dependency.kind.as_deref() != Some("dev"))
        {
            ensure!(
                dependency.kind.is_none()
                    && matches!(
                        dependency.name.as_str(),
                        "ng-gateway-sdk" | "ng-proto-iec61850"
                    ),
                "Engineering adapter {} has forbidden dependency {}",
                package.name,
                dependency.name
            );
        }
        ensure!(
            package.targets.iter().all(|target| target
                .kind
                .iter()
                .all(|kind| matches!(kind.as_str(), "lib" | "test"))
                && target
                    .crate_types
                    .iter()
                    .all(|kind| matches!(kind.as_str(), "lib" | "rlib" | "bin"))),
            "Engineering adapter {} cannot own a driver, runtime binary or build script",
            package.name
        );
        println!("Engineering adapter boundary verified: {}", package.name);
    }
    ensure!(count > 0, "No protocol kernel packages were inspected");
    Ok(())
}

/// Inspect authored Rust modules rather than matching comments, strings or imported SDK paths.
fn inspect_module_boundary(package: &Package, driver: bool) -> Result<()> {
    let source = package
        .manifest_path
        .parent()
        .context("manifest has no parent")?
        .join("src");
    if driver {
        ensure!(
            !source.join("protocol").exists() && !source.join("protocol.rs").exists(),
            "{} retains a legacy src/protocol module after acquiring a native kernel",
            package.name
        );
    }
    let mut pending = vec![source];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in
            fs::read_dir(&directory).with_context(|| format!("read {}", directory.display()))?
        {
            let entry = entry?;
            let kind = entry.file_type()?;
            ensure!(
                !kind.is_symlink(),
                "authored protocol module cannot be a symlink: {}",
                entry.path().display()
            );
            if kind.is_dir() {
                pending.push(entry.path());
            } else if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "rs")
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    ensure!(
        !files.is_empty(),
        "{} has no inspected Rust sources",
        package.name
    );
    for file in files {
        let input = fs::read_to_string(&file)?;
        let syntax =
            syn::parse_file(&input).with_context(|| format!("parse {}", file.display()))?;
        let mut policy = ModulePolicy {
            driver,
            violations: Vec::new(),
        };
        policy.visit_file(&syntax);
        ensure!(
            policy.violations.is_empty(),
            "{}: {}",
            file.display(),
            policy.violations.join("; ")
        );
    }
    Ok(())
}

/// This narrow source gate enforces module/export ownership, not runtime behavior or all P01 rules.
struct ModulePolicy {
    driver: bool,
    violations: Vec<&'static str>,
}

impl<'ast> Visit<'ast> for ModulePolicy {
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if self.driver && item.ident == "protocol" {
            self.violations.push(
                "extracted driver must name the actual adapter owner, not define mod protocol",
            );
        }
        syn::visit::visit_item_mod(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if !matches!(item.vis, Visibility::Inherited) {
            self.violations.push(
                "protocol kernels and extracted drivers cannot retain compatibility re-exports",
            );
        }
        syn::visit::visit_item_use(self, item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SDK supervision imports and documented examples are not legacy module declarations.
    #[test]
    fn native_adapter_owner_and_real_namespace_imports_pass() -> Result<()> {
        let syntax = syn::parse_file(
            r#"
            mod connection { use ng_gateway_sdk::supervision::protocol::Session; }
            const EXAMPLE: &str = "pub mod protocol; pub use old::*;";
        "#,
        )?;
        let mut policy = ModulePolicy {
            driver: true,
            violations: Vec::new(),
        };
        policy.visit_file(&syntax);
        ensure!(policy.violations.is_empty());
        Ok(())
    }

    /// Inline nesting, cfg and restricted visibility cannot hide the obsolete namespace/export.
    #[test]
    fn legacy_protocol_and_every_visibility_reexport_fail() -> Result<()> {
        for input in [
            "mod protocol {}",
            "#[cfg(any())] mod nested { mod protocol {} }",
            "pub use ng_proto_mc::frame::Format;",
            "pub(crate) use old::Session;",
        ] {
            let syntax = syn::parse_file(input)?;
            let mut policy = ModulePolicy {
                driver: true,
                violations: Vec::new(),
            };
            policy.visit_file(&syntax);
            ensure!(
                !policy.violations.is_empty(),
                "unchecked forbidden source: {input}"
            );
        }
        Ok(())
    }
}
